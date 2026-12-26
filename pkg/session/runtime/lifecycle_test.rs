// Copyright 2026 AsterSQL.

use super::session_factory::{KeyspaceSessionFactory, TargetTransport};
use astersql_domain_serverinfo::{EtcdClient, MemoryEtcdClient};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[test]
fn commit_cleanup_retires_the_killed_memory_hook_before_storage_commit() {
    use astersql_util_memory::tracker::{LabelForMemDB, LabelForSession, NewTracker};
    use astersql_util_sqlkiller::sqlkiller::{QueryInterrupted, SQLKiller};

    let (_, session) = super::CreateUnbootstrappedAnalyzeSessionForTest().unwrap();
    for sql in [
        "create database if not exists test",
        "use test",
        "create table commit_cleanup (id int)",
        "begin pessimistic",
        "insert into commit_cleanup values (1)",
    ] {
        session.execute(sql).unwrap();
    }
    for _ in 0..6 {
        session
            .execute("insert into commit_cleanup select * from commit_cleanup")
            .unwrap();
    }

    let mut root = NewTracker(LabelForSession, -1);
    root.IsRootTrackerOfSess = true;
    root.Killer = Some(Box::new(SQLKiller::default()));
    let mut footprint = NewTracker(LabelForMemDB, -1);
    footprint.AttachTo(&mut *root);
    root.Killer
        .as_ref()
        .unwrap()
        .SendKillSignal(QueryInterrupted);
    let report = Arc::new(move |bytes| {
        // Keep the attached tracker's parent alive for each report.
        let _root = &root;
        footprint.ReplaceBytesUsed(bytes);
    });
    let active_report = Arc::downgrade(&report);
    let cleanup_observed = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&cleanup_observed);
    let cleanup_probe = astersql_kv::TransactionSchemaChecker(Arc::new(move |_| {
        observed.store(true, Ordering::Relaxed);
        // Mock KV reports memory on mutation. Emulate a last footprint report at
        // the storage commit boundary if the original callback is still installed.
        if let Some(report) = active_report.upgrade() {
            report(4096);
        }
        Ok(())
    }));
    {
        let mut state = session.state.borrow_mut();
        let transaction = state.transaction.as_mut().unwrap();
        transaction.SetMemoryFootprintChangeHook(Box::new(move |bytes| report(bytes as i64)));
        transaction.SetOption(astersql_kv::SchemaChecker, Some(Box::new(cleanup_probe)));
    }

    session.finish_transaction(true).expect("commit succeeds");
    assert!(cleanup_observed.load(Ordering::Relaxed));
    let mut result = session
        .execute("select count(*) from commit_cleanup")
        .unwrap()
        .remove(0);
    assert_eq!(result.next_row().unwrap(), Some(vec!["64".to_owned()]));
}

#[test]
fn crossks_align_lifecycle_opens_store_before_virtual_registration() {
    let (domain, _) = super::CreateAnalyzeSession().unwrap();
    let etcd = Arc::new(MemoryEtcdClient::default());
    let seen = Arc::new(AtomicBool::new(false));
    let store_etcd = etcd.clone();
    let store_seen = seen.clone();
    let client = etcd.clone();
    let factory = Arc::new(KeyspaceSessionFactory::with_openers(
        Arc::new(move |_| {
            store_seen.store(!store_etcd.Snapshot().is_empty(), Ordering::Release);
            Err(astersql_domain_crossks::ManagerError(
                "Store open failed".into(),
            ))
        }),
        Arc::new(move |_| {
            Ok(TargetTransport {
                server: client.clone() as Arc<dyn EtcdClient>,
                schema: Arc::new(astersql_ddl_schemaver::MemoryEtcdClient::default()),
            })
        }),
    ));
    factory.install_on_domain(&domain, "SYSTEM".into()).unwrap();
    assert!(
        domain
            .cross_ks_manager()
            .unwrap()
            .get_or_create("tenant-lifecycle")
            .is_err()
    );
    domain.close();
    assert!(etcd.Snapshot().is_empty());
    assert!(
        !seen.load(Ordering::Acquire),
        "Go opens Store before publishing the virtual server"
    );
}

struct Fixture {
    domain: Arc<astersql_domain::Domain>,
    kv: astersql_store_mockstore_mockstorage::KVStore,
    server: Arc<MemoryEtcdClient>,
    protocol: Arc<astersql_ddl_schemaver::MemoryEtcdClient>,
}
impl Fixture {
    fn new() -> Self {
        let kv = astersql_store_mockstore_mockstorage::KVStore::NewMemoryWithWallClockTSO();
        let storage = Arc::try_unwrap(
            astersql_store_mockstore_mockstorage::NewMockStorage(kv.clone(), None).unwrap(),
        )
        .ok()
        .unwrap();
        let domain = Arc::new(astersql_domain::Domain::new(
            storage,
            Arc::new(astersql_domain::KvInfoSchemaLoader::new()),
            Default::default(),
        ));
        domain.init().unwrap();
        domain
            .ddl_create_database_with_id(
                "mysql",
                true,
                Some(astersql_meta_metadef::SystemDatabaseID),
            )
            .unwrap();
        let session = super::BootstrapCanonicalDomain(domain.clone()).unwrap();
        session
            .execute("CREATE TABLE test.lifecycle_target (id INT PRIMARY KEY)")
            .unwrap();
        Self {
            domain,
            kv,
            server: Arc::new(MemoryEtcdClient::default()),
            protocol: Arc::new(astersql_ddl_schemaver::MemoryEtcdClient::default()),
        }
    }
    fn factory(&self, owned: bool) -> Arc<KeyspaceSessionFactory> {
        let storage = self.domain.storage_handle();
        let server = self.server.clone();
        let protocol = self.protocol.clone();
        Arc::new(KeyspaceSessionFactory::with_openers(
            Arc::new(move |keyspace| {
                Ok(super::session_factory::TargetSessionStore::new(
                    storage.clone(),
                    keyspace.to_owned(),
                    owned,
                ))
            }),
            Arc::new(move |_| {
                Ok(TargetTransport {
                    server: server.clone(),
                    schema: protocol.clone(),
                })
            }),
        ))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.domain.close();
        let _ = self.kv.Close();
    }
}

#[test]
fn crossks_align_lifecycle_public_components_load_only_system_schema_and_close_once() {
    let f = Fixture::new();
    let factory = f.factory(true);
    factory
        .install_on_domain(&f.domain, "source".into())
        .unwrap();
    let manager = f.domain.cross_ks_manager().unwrap();
    let runtime = manager.get_or_create("tenant-lifecycle").unwrap();
    let schema = runtime.info_cache().schema().unwrap().CompleteInfoSchema();
    assert!(
        schema
            .SchemaByName(&astersql_infoschema::CiString::new("mysql"))
            .is_some()
    );
    assert!(
        schema
            .SchemaByName(&astersql_infoschema::CiString::new("test"))
            .is_none()
    );
    assert!(runtime.server_info_id().is_some());
    assert_eq!(f.kv.CloseCount(), 0);
    runtime.close();
    runtime.close();
    manager.close();
    assert_eq!(f.kv.CloseCount(), 1);
    assert!(f.server.Snapshot().is_empty());
    use astersql_ddl_schemaver::EtcdClient;
    assert!(
        f.protocol
            .Get(
                &astersql_ddl_schemaver::Context::Background(),
                "/tidb/ddl/all_schema_versions/",
                true
            )
            .unwrap()
            .Kvs
            .is_empty()
    );
}

#[test]
fn min_job_id_refresher_can_be_skipped_for_session_count() {
    let f = Fixture::new();
    let hook_called = Arc::new(AtomicBool::new(false));
    let called = Arc::clone(&hook_called);
    let factory = Arc::new(
        KeyspaceSessionFactory::with_openers(
            {
                let storage = f.domain.storage_handle();
                Arc::new(move |keyspace| {
                    Ok(super::session_factory::TargetSessionStore::new(
                        storage.clone(),
                        keyspace.to_owned(),
                        false,
                    ))
                })
            },
            {
                let server = Arc::clone(&f.server);
                let protocol = Arc::clone(&f.protocol);
                Arc::new(move |_| {
                    Ok(TargetTransport {
                        server: server.clone(),
                        schema: protocol.clone(),
                    })
                })
            },
        )
        .with_min_job_id_refresher_hook(Arc::new(move |should_run| {
            called.store(true, Ordering::Release);
            assert!(
                *should_run,
                "the production default must start the refresher"
            );
            *should_run = false;
        })),
    );
    factory
        .install_on_domain(&f.domain, "source".into())
        .unwrap();
    let manager = f.domain.cross_ks_manager().unwrap();
    let runtime = manager.get_or_create("tenant-session-count").unwrap();

    assert!(hook_called.load(Ordering::Acquire));
    assert_eq!(runtime.coordinator().internal_session_count(), 0);

    manager.close();
}

#[test]
fn crossks_align_lifecycle_shared_system_store_survives_idle_eviction() {
    let f = Fixture::new();
    f.factory(false)
        .install_on_domain(&f.domain, "source".into())
        .unwrap();
    let manager = f.domain.cross_ks_manager().unwrap();
    let handle = manager.acquire("SYSTEM", "lifecycle-holder").unwrap();
    manager.sweep_idle_runtimes(std::time::Duration::ZERO);
    assert!(manager.get("SYSTEM").is_some());
    handle.release(false);
    manager.set_last_release_at(
        "SYSTEM",
        std::time::Instant::now() - std::time::Duration::from_secs(1),
    );
    manager.sweep_idle_runtimes(std::time::Duration::ZERO);
    assert!(manager.get("SYSTEM").is_none());
    assert_eq!(f.kv.CloseCount(), 0);
    super::ConcreteSession::new(f.domain.clone())
        .execute("SELECT * FROM test.lifecycle_target")
        .unwrap();
    assert!(f.server.Snapshot().is_empty());
    manager.close();
    assert_eq!(f.kv.CloseCount(), 0);
}

#[test]
fn crossks_align_lifecycle_transport_failure_closes_owned_store_before_registration() {
    let f = Fixture::new();
    let storage = f.domain.storage_handle();
    let factory = Arc::new(KeyspaceSessionFactory::with_openers(
        Arc::new(move |keyspace| {
            Ok(super::session_factory::TargetSessionStore::new(
                storage.clone(),
                keyspace.into(),
                true,
            ))
        }),
        Arc::new(|_| {
            Err(astersql_domain_crossks::ManagerError(
                "transport unavailable".into(),
            ))
        }),
    ));
    factory
        .install_on_domain(&f.domain, "source".into())
        .unwrap();
    let error = f
        .domain
        .cross_ks_manager()
        .unwrap()
        .get_or_create("tenant-lifecycle")
        .err()
        .unwrap();
    assert!(error.0.contains("transport unavailable"));
    assert_eq!(f.kv.CloseCount(), 1);
    assert!(f.server.Snapshot().is_empty());
}

#[test]
fn crossks_align_lifecycle_schema_init_failure_removes_registration_and_store() {
    let f = Fixture::new();
    f.protocol.FailPuts(1);
    f.factory(true)
        .install_on_domain(&f.domain, "source".into())
        .unwrap();
    assert!(
        f.domain
            .cross_ks_manager()
            .unwrap()
            .get_or_create("tenant-lifecycle")
            .is_err()
    );
    assert_eq!(f.kv.CloseCount(), 1);
    assert!(f.server.Snapshot().is_empty());
}

#[test]
fn crossks_align_lifecycle_invalid_server_state_removes_registration_and_store() {
    let f = Fixture::new();
    use astersql_ddl_schemaver::EtcdClient;
    f.protocol
        .Put(
            &astersql_ddl_schemaver::Context::Background(),
            astersql_ddl_util::ServerGlobalState,
            "invalid",
            None,
        )
        .unwrap();
    f.factory(true)
        .install_on_domain(&f.domain, "source".into())
        .unwrap();
    let error = f
        .domain
        .cross_ks_manager()
        .unwrap()
        .get_or_create("tenant-lifecycle")
        .err()
        .unwrap();
    assert!(error.0.contains("state"));
    assert_eq!(f.kv.CloseCount(), 1);
    assert!(f.server.Snapshot().is_empty());
}

#[test]
fn crossks_align_lifecycle_factory_submits_durable_job_without_consuming_it() {
    let f = Fixture::new();
    f.factory(false)
        .install_on_domain(&f.domain, "source".into())
        .unwrap();
    let runtime = f
        .domain
        .cross_ks_manager()
        .unwrap()
        .get_or_create("tenant-lifecycle")
        .unwrap();
    let table = f.domain.table_by_name("test", "lifecycle_target").unwrap();
    let db = f
        .domain
        .info_schema()
        .AllSchemas()
        .into_iter()
        .find(|db| db.name.lower == "test")
        .unwrap();
    let cancelled = Arc::new(astersql_domain_crossks::Cancellation::default());
    let timer = cancelled.clone();
    let cancel = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        timer.cancel();
    });
    let result = runtime.alter_table_mode(
        &cancelled,
        astersql_domain_crossks::AlterTableModeTarget {
            schema_id: db.id,
            schema_name: "test".into(),
            table_id: table.ID,
            table_name: "lifecycle_target".into(),
            current_mode: astersql_domain_crossks::TableMode::Normal,
            target_mode: astersql_domain_crossks::TableMode::Import,
        },
    );
    cancel.join().unwrap();
    assert!(result.is_err());
    let pool = super::system_session::SystemSessionPool::new(f.domain.clone());
    let lease = pool.acquire().unwrap();
    let rows = lease
        .query("SELECT job_meta FROM mysql.tidb_ddl_job")
        .unwrap();
    assert_eq!(rows.len(), 1);
    let job = astersql_meta::decode_go_history_job(rows[0][0].as_bytes()).unwrap();
    assert_eq!(job.tp, 75);
    assert_eq!(job.table_id, table.ID);
    assert_eq!(job.state, astersql_meta_model::group_3::JobState::Queueing);
    assert!(
        lease
            .query("SELECT job_meta FROM mysql.tidb_ddl_history")
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        f.domain
            .table_by_name("test", "lifecycle_target")
            .unwrap()
            .Mode,
        astersql_meta_model::TableMode::TableModeNormal
    );
    assert!(
        f.server
            .Snapshot()
            .contains_key("/tidb/ddl/add_ddl_job_general")
    );
    assert_eq!(runtime.coordinator().internal_session_count(), 0);
    drop(lease);
    pool.close();
    runtime.close();
}

struct FailingRegistration {
    inner: Arc<MemoryEtcdClient>,
    after_put: bool,
}
impl astersql_domain_serverinfo::EtcdClient for FailingRegistration {
    fn GrantLease(
        &self,
        context: &astersql_domain_serverinfo::Context,
        ttl: i32,
    ) -> Result<i64, astersql_domain_serverinfo::SyncError> {
        if !self.after_put {
            return Err(astersql_domain_serverinfo::SyncError(
                "injected lease grant".into(),
            ));
        }
        self.inner.GrantLease(context, ttl)
    }
    fn Get(
        &self,
        context: &astersql_domain_serverinfo::Context,
        key: &str,
        prefix: bool,
    ) -> Result<Vec<astersql_domain_serverinfo::KeyValue>, astersql_domain_serverinfo::SyncError>
    {
        self.inner.Get(context, key, prefix)
    }
    fn Put(
        &self,
        context: &astersql_domain_serverinfo::Context,
        key: &str,
        value: Vec<u8>,
        lease: Option<i64>,
    ) -> Result<(), astersql_domain_serverinfo::SyncError> {
        self.inner.Put(context, key, value, lease)?;
        Err(astersql_domain_serverinfo::SyncError(
            "injected registration response loss".into(),
        ))
    }
    fn Delete(
        &self,
        context: &astersql_domain_serverinfo::Context,
        key: &str,
    ) -> Result<(), astersql_domain_serverinfo::SyncError> {
        self.inner.Delete(context, key)
    }
    fn DeletePrefix(
        &self,
        context: &astersql_domain_serverinfo::Context,
        key: &str,
    ) -> Result<(), astersql_domain_serverinfo::SyncError> {
        self.inner.DeletePrefix(context, key)
    }
    fn RevokeLease(
        &self,
        context: &astersql_domain_serverinfo::Context,
        lease: i64,
    ) -> Result<(), astersql_domain_serverinfo::SyncError> {
        self.inner.RevokeLease(context, lease)
    }
}

#[test]
fn crossks_align_lifecycle_registration_lease_and_response_failure_cleanup() {
    for after_put in [false, true] {
        let f = Fixture::new();
        let storage = f.domain.storage_handle();
        let server = Arc::new(FailingRegistration {
            inner: f.server.clone(),
            after_put,
        });
        let protocol = f.protocol.clone();
        let factory = Arc::new(KeyspaceSessionFactory::with_openers(
            Arc::new(move |ks| {
                Ok(super::session_factory::TargetSessionStore::new(
                    storage.clone(),
                    ks.into(),
                    true,
                ))
            }),
            Arc::new(move |_| {
                Ok(TargetTransport {
                    server: server.clone(),
                    schema: protocol.clone(),
                })
            }),
        ));
        factory
            .install_on_domain(&f.domain, "source".into())
            .unwrap();
        assert!(
            f.domain
                .cross_ks_manager()
                .unwrap()
                .get_or_create("tenant-lifecycle")
                .is_err()
        );
        assert_eq!(f.kv.CloseCount(), 1);
        assert!(f.server.Snapshot().is_empty());
    }
}

#[test]
fn crossks_align_lifecycle_schema_reload_failure_cleans_registered_resources() {
    let f = Fixture::new();
    use astersql_util_codec::{EncodeBytes, EncodeUint};
    let hash = EncodeBytes(
        EncodeUint(EncodeBytes(vec![b'm'], b"DBs"), b'h' as u64),
        format!("DB:{}", astersql_meta_metadef::SystemDatabaseID).as_bytes(),
    );
    let mut txn = f
        .domain
        .storage_handle()
        .with_storage(|store| store.Begin(&[]))
        .unwrap();
    txn.Delete(super::kv::Key(hash)).unwrap();
    txn.Commit(&super::kv::Context::default()).unwrap();
    f.factory(true)
        .install_on_domain(&f.domain, "source".into())
        .unwrap();
    let error = f
        .domain
        .cross_ks_manager()
        .unwrap()
        .get_or_create("tenant-lifecycle")
        .err()
        .unwrap();
    assert!(error.0.contains("system database not found"));
    assert_eq!(f.kv.CloseCount(), 1);
    assert!(f.server.Snapshot().is_empty());
}

#[test]
fn crossks_align_lifecycle_session_commit_uses_shared_validator_and_recovers() {
    let f = Fixture::new();
    let validator: Arc<astersql_infoschema_isvalidator::Validator> = Arc::from(
        astersql_infoschema_isvalidator::new(std::time::Duration::from_secs(1)),
    );
    validator.set_schema_checker_retry_for_test(std::time::Duration::ZERO, 1);
    let version = f.domain.info_schema().SchemaMetaVersion();
    let ts = f
        .domain
        .storage_handle()
        .with_storage(|store| store.CurrentVersion("global"))
        .unwrap()
        .Ver;
    validator.update(ts, version, version, None);
    let pool = super::system_session::SystemSessionPool::new_with_validator(
        f.domain.clone(),
        Default::default(),
        Some(validator.clone()),
    );
    let lease = pool.acquire().unwrap();
    lease.query("BEGIN").unwrap();
    lease
        .query("INSERT INTO test.lifecycle_target VALUES (1)")
        .unwrap();
    validator.stop();
    let commit = lease.query("COMMIT");
    assert!(
        commit.is_err(),
        "stopped shared validator must prevent SQL writes from committing"
    );
    validator.restart(version);
    let ts = f
        .domain
        .storage_handle()
        .with_storage(|store| store.CurrentVersion("global"))
        .unwrap()
        .Ver;
    validator.update(ts, version, version, None);
    assert!(
        lease
            .query("SELECT * FROM test.lifecycle_target")
            .unwrap()
            .is_empty()
    );
    lease.query("BEGIN").unwrap();
    lease
        .query("INSERT INTO test.lifecycle_target VALUES (2)")
        .unwrap();
    lease.query("COMMIT").unwrap();
    assert_eq!(
        lease.query("SELECT * FROM test.lifecycle_target").unwrap(),
        vec![vec!["2".to_owned()]]
    );
    drop(lease);
    pool.close();
}

#[test]
fn crossks_align_lifecycle_automatic_gc_is_installed_and_stops_with_manager() {
    let f = Fixture::new();
    f.factory(false)
        .install_on_domain(&f.domain, "source".into())
        .unwrap();
    let manager = f.domain.cross_ks_manager().unwrap();
    assert!(
        manager
            .restart_idle_gc_for_test(
                std::time::Duration::from_millis(10),
                std::time::Duration::ZERO,
            )
            .unwrap(),
        "factory installation must start the Go idle runtime sweep loop"
    );
    let handle = manager.acquire("SYSTEM", "automatic-gc-holder").unwrap();
    handle.release(false);
    manager.set_last_release_at(
        "SYSTEM",
        std::time::Instant::now() - std::time::Duration::from_secs(1),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    while manager.get("SYSTEM").is_some() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let evicted = manager.get("SYSTEM").is_none();
    manager.close();
    manager.close();
    assert!(
        evicted,
        "installed idle runtime sweep loop must evict expired runtimes"
    );
    assert_eq!(f.kv.CloseCount(), 0);
    assert!(f.server.Snapshot().is_empty());
}

#[test]
fn crossks_align_lifecycle_shared_validator_checks_related_table_deltas() {
    for related in [false, true] {
        let f = Fixture::new();
        let validator: Arc<astersql_infoschema_isvalidator::Validator> = Arc::from(
            astersql_infoschema_isvalidator::new(std::time::Duration::from_secs(30)),
        );
        let version = f.domain.info_schema().SchemaMetaVersion();
        let table = f
            .domain
            .table_by_name("test", "lifecycle_target")
            .unwrap()
            .ID;
        let ts = f
            .domain
            .storage_handle()
            .with_storage(|s| s.CurrentVersion("global"))
            .unwrap()
            .Ver;
        validator.update(ts, version - 1, version, None);
        let pool = super::system_session::SystemSessionPool::new_with_validator(
            f.domain.clone(),
            Default::default(),
            Some(validator.clone()),
        );
        let lease = pool.acquire().unwrap();
        lease.query("BEGIN").unwrap();
        lease
            .query("INSERT INTO test.lifecycle_target VALUES (3)")
            .unwrap();
        let change = astersql_infoschema_isvalidator::RelatedSchemaChange {
            phy_tbl_ids: vec![if related { table } else { table + 10000 }],
            action_types: vec![75],
        };
        validator.update(ts, version, version + 1, Some(&change));
        let result = lease.query("COMMIT");
        if related {
            assert!(result.unwrap_err().to_string().contains("8028"));
            assert!(
                lease
                    .query("SELECT * FROM test.lifecycle_target")
                    .unwrap()
                    .is_empty()
            );
        } else {
            result.unwrap();
            assert_eq!(
                lease.query("SELECT * FROM test.lifecycle_target").unwrap(),
                vec![vec!["3".to_owned()]]
            );
        }
        drop(lease);
        pool.close();
    }
}

#[test]
fn crossks_align_lifecycle_expired_validator_rejects_writes_but_read_only_commit_succeeds() {
    let f = Fixture::new();
    let validator: Arc<astersql_infoschema_isvalidator::Validator> = Arc::from(
        astersql_infoschema_isvalidator::new(std::time::Duration::from_secs(1)),
    );
    validator.set_schema_checker_retry_for_test(std::time::Duration::ZERO, 1);
    let version = f.domain.info_schema().SchemaMetaVersion();
    let pool = super::system_session::SystemSessionPool::new_with_validator(
        f.domain.clone(),
        Default::default(),
        Some(validator.clone()),
    );
    let lease = pool.acquire().unwrap();
    validator.stop();
    lease.query("BEGIN").unwrap();
    lease.query("SELECT * FROM test.lifecycle_target").unwrap();
    lease.query("COMMIT").unwrap();
    validator.restart(version);
    let ts = f
        .domain
        .storage_handle()
        .with_storage(|s| s.CurrentVersion("global"))
        .unwrap()
        .Ver;
    validator.update(ts - (2000 << 18), version, version, None);
    lease.query("BEGIN").unwrap();
    lease
        .query("INSERT INTO test.lifecycle_target VALUES (4)")
        .unwrap();
    assert!(
        lease
            .query("COMMIT")
            .unwrap_err()
            .to_string()
            .contains("8027")
    );
    validator.update(ts, version, version, None);
    assert!(
        lease
            .query("SELECT * FROM test.lifecycle_target")
            .unwrap()
            .is_empty()
    );
    drop(lease);
    pool.close();
}

/// ff54393a0c changes the baseline and restoration assertion, not hint application.
#[test]
fn port_ff54393a0c_restores_actual_statement_tracker_to_explicit_baseline() {
    let (_domain, session) = super::CreateAnalyzeSession().expect("canonical session");
    for sql in [
        "use test",
        "create table t(a int, b int, index idx(a))",
        "set @@tidb_mem_quota_query = 536870912",
        "select a, b from t",
    ] {
        session
            .execute(sql)
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    let baseline = session
        .last_statement_tracker
        .borrow()
        .as_ref()
        .unwrap()
        .GetBytesLimit();
    assert_eq!(baseline, 536870912);
    session.execute("create global binding for select * from t using select /*+ MAX_EXECUTION_TIME(100), SET_VAR(TIKV_CLIENT_READ_TIMEOUT=20), MEMORY_QUOTA(2 GB) */ * from t use index(idx)").unwrap();
    session.execute("select * from t").unwrap();
    // Keep the existing hint matching assertions; this commit changes only
    // how the ordinary statement's real tracker baseline is established.
    assert_eq!(session.LastStatementHintsForTest(), (2147483648, 100));
    session.execute("select a, b from t").unwrap();
    assert_eq!(
        session
            .last_statement_tracker
            .borrow()
            .as_ref()
            .unwrap()
            .GetBytesLimit(),
        baseline
    );
    assert_eq!(session.LastStatementHintsForTest().1, 0);
}

#[test]
fn port_f95ec32c8c_runtime_global_cache_lifecycle_and_system_keyspace() {
    use astersql_ddl_schemaver::EtcdClient as _;
    use astersql_sessionctx_variable::GlobalVarAccessor;
    for target in ["tenant-globals", "SYSTEM"] {
        let origin = Fixture::new();
        let origin_session = super::ConcreteSession::new(origin.domain.clone());
        origin_session.execute("UPDATE mysql.global_variables SET variable_value='13' WHERE variable_name='cte_max_recursion_depth'").unwrap();
        let mut origin_rows = origin_session.execute("SELECT variable_value FROM mysql.global_variables WHERE variable_name='cte_max_recursion_depth'").unwrap();
        assert_eq!(
            origin_rows[0].next_row().unwrap().unwrap(),
            vec!["13".to_owned()]
        );
        origin_rows[0].close().unwrap();
        let fixture = Fixture::new();
        let session = super::ConcreteSession::new(fixture.domain.clone());
        session.execute("REPLACE INTO mysql.global_variables (variable_name, variable_value) VALUES ('cte_max_recursion_depth', '7')").unwrap();
        fixture
            .factory(false)
            .install_on_domain(&origin.domain, "origin".into())
            .unwrap();
        let manager = origin.domain.cross_ks_manager().unwrap();
        let handle = manager.acquire(target, "port-f95ec32c8c").unwrap();
        let runtime = manager.get(target).unwrap();
        let cache = origin.domain.get_ks_global_var_accessor(target).unwrap();
        assert!(!runtime.global_var_refresh_started());
        assert_eq!(
            cache.get_global_sys_var("cte_max_recursion_depth").unwrap(),
            "7"
        );
        assert!(runtime.global_var_refresh_started());
        session.execute("UPDATE mysql.global_variables SET variable_value='abc' WHERE variable_name='cte_max_recursion_depth'").unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            fixture
                .protocol
                .Put(
                    &astersql_ddl_schemaver::Context::Background(),
                    astersql_domain_crossks::global_vars::SYS_VAR_CACHE_KEY,
                    "",
                    None,
                )
                .unwrap();
            if cache.get_global_sys_var("cte_max_recursion_depth").unwrap() == "1000" {
                break;
            }
            assert!(
                std::time::Instant::now() < until,
                "target cache did not observe notification"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert_eq!(manager.active_holder_len(target), Some(1));
        handle.release(false);
        assert_eq!(manager.active_holder_len(target), Some(0));
        manager.close_ks(target);
        assert!(runtime.is_closed());
        assert!(runtime.global_var_refresh_started());
        assert_eq!(
            runtime
                .global_var_accessor()
                .unwrap()
                .get_global_sys_var("cte_max_recursion_depth")
                .unwrap(),
            "1000"
        );
        fixture
            .domain
            .storage_handle()
            .with_storage(|store| store.CurrentVersion("global"))
            .unwrap();
    }
}

#[test]
fn test_execute_stmt_impl_commit_6375454() {
    use astersql_kv::{RPCInterceptor, RequestKind, ResourceGroupName, RpcInterceptor, RpcRequest};
    let (_, session) = super::CreateUnbootstrappedAnalyzeSessionForTest().unwrap();
    session
        .execute("create resource group rg93 ru_per_sec=1000")
        .unwrap();
    session.execute("set resource group rg93").unwrap();
    let checker =
        astersql_testkit_testfailpoint::enable("TxnResourceGroupChecker", "return(default)");
    session.execute("begin pessimistic").unwrap();
    drop(checker);
    let txn_group = || {
        let state = session.state.borrow();
        let txn = state.transaction.as_ref().unwrap();
        (
            txn.StartTS(),
            txn.GetOption(ResourceGroupName)
                .unwrap()
                .downcast_ref::<String>()
                .unwrap()
                .clone(),
        )
    };
    let (start, name) = txn_group();
    assert_eq!(name, "rg93");
    let other = super::ConcreteSession::new(session.domain().clone());
    other.execute("drop resource group rg93").unwrap();
    session.execute("select 1").unwrap();
    assert_eq!(txn_group(), (start, "default".into()));
    assert_eq!(session.cop_resource_group_name(), "default");
    {
        let state = session.state.borrow();
        let txn = state.transaction.as_ref().unwrap();
        let check = txn
            .GetOption(RPCInterceptor)
            .unwrap()
            .downcast_ref::<RpcInterceptor>()
            .unwrap();
        for kind in [
            RequestKind::PessimisticLock,
            RequestKind::Prewrite,
            RequestKind::Commit,
        ] {
            check(&mut RpcRequest {
                Kind: kind,
                ResourceGroupName: txn_group().1,
            })
            .unwrap();
        }
    }
    session.execute("commit").unwrap();
}

#[test]
fn crossks_job_check_shares_ordinary_runtime() {
    let f = Fixture::new();
    f.factory(false)
        .install_on_domain(&f.domain, "source".into())
        .unwrap();
    let manager = f.domain.cross_ks_manager().unwrap();
    let ordinary = manager.acquire("tenant", "ordinary").unwrap();
    let check = manager.acquire("tenant", "test/job-check").unwrap();
    let pool = check.system_session_pool();
    assert!(Arc::ptr_eq(&pool, &ordinary.system_session_pool()));
    let pool = (pool.as_ref() as &dyn std::any::Any)
        .downcast_ref::<super::system_session::SystemSessionPool>()
        .unwrap();
    for sql in [
        "select count(1) from mysql.tidb_ddl_job",
        "select count(1) from mysql.tidb_import_jobs where status in ('pending', 'running')",
    ] {
        assert_eq!(pool.acquire().unwrap().query(sql).unwrap().len(), 1);
    }
    check.release(true);
    assert!(manager.has_active_holder("tenant", "ordinary"));
    ordinary.release(false);
    assert_eq!(manager.active_holder_len("tenant"), Some(0));
    manager.close();
}

#[test]
fn crossks_canceled_store_open_skips_runtime_initialization() {
    for (ks, owned) in [("tenant", true), ("SYSTEM", false)] {
        let f = Fixture::new();
        let ctx = astersql_domain_crossks::Cancellation::default();
        let cancel = ctx.clone();
        let storage = f.domain.storage_handle();
        let factory = Arc::new(KeyspaceSessionFactory::with_openers(
            Arc::new(move |keyspace| {
                cancel.cancel();
                Ok(super::session_factory::TargetSessionStore::new(
                    storage.clone(),
                    keyspace.into(),
                    owned,
                ))
            }),
            Arc::new(|_| panic!("canceled open proceeded to server registration")),
        ));
        factory
            .install_on_domain(&f.domain, "source".into())
            .unwrap();
        assert_eq!(
            f.domain
                .acquire_ks_runtime_with_context(&ctx, ks, "holder")
                .err()
                .unwrap(),
            "context canceled"
        );
        let manager = f.domain.cross_ks_manager().unwrap();
        assert!(manager.all_keyspaces().is_empty());
        assert_eq!(manager.active_holder_len(ks), None);
        assert_eq!(f.kv.CloseCount(), if owned { 1 } else { 0 });
        manager.close();
    }
}

#[test]
fn active_jobs_count_preserves_read_and_close_errors() {
    use super::system_session::finish_count;
    let row = || Ok(Some(vec!["42".to_owned()]));
    assert_eq!(finish_count(row(), Ok(())), Ok(42));
    assert_eq!(
        finish_count(row(), Err("close".into())).unwrap_err(),
        "close"
    );
    assert_eq!(
        finish_count(Err("read".into()), Err("close".into())).unwrap_err(),
        "read"
    );
    assert!(finish_count(Ok(None), Ok(())).is_err());
}
