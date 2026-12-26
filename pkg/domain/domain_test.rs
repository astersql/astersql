// Copyright 2026 AsterSQL.

// Domain 中 ANALYZE TABLE SQL 识别逻辑的单元测试。
//
// `ANALYZE TABLE` 用于收集表的统计信息（statistics），供优化器估算代价。
// 本测试核对 `is_analyze_table_sql` 对语句前缀的判定是否与 TiDB 一致：
// 仅匹配以 analyze table 开头的语句，排除普通查询与 explain analyze 等变体。

/// 验证 analyze table 前缀识别与 TiDB 语句前缀规则一致。
#[test]
fn canonical_analyze_sql_detection_matches_tidb_statement_prefixes() {
    use crate::domain::is_analyze_table_sql;
    // 正例：大小写、空白与库名修饰均应识别为 ANALYZE TABLE。
    for sql in [
        "analyze table t",
        " ANALYZE TABLE db.t",
        "\nAnalyze Table `t`",
        "/* axxxx */ analyze table test.t",
        "/*\n\t\t/*> this is a\n\t\t/*> multiple-line comment\n\t\t/*> */ analyze table test.t",
        "/*+ hint */ analyze table test.t",
        "/*+ hint */analyze table test.t",
    ] {
        assert!(is_analyze_table_sql(sql), "{sql}");
    }
    // 反例：普通 SELECT、analyze index、explain analyze 均不应匹配。
    for sql in ["select 1", "analyze index t", "explain analyze table t"] {
        assert!(!is_analyze_table_sql(sql), "{sql}");
    }
}

#[test]
fn sequence_cache_one_uses_canonical_store() {
    use std::sync::Arc;
    let storage = Arc::try_unwrap(
        astersql_store_mockstore_mockstorage::NewMockStorage(
            astersql_store_mockstore_mockstorage::KVStore::NewMemoryWithWallClockTSO(),
            None,
        )
        .unwrap(),
    )
    .unwrap_or_else(|_| panic!("mock storage has another owner"));
    let handle = Arc::new(crate::StorageHandle::new(storage));
    let make_domain = || {
        crate::Domain::new_with_storage_handle(
            handle.clone(),
            Arc::new(crate::KvInfoSchemaLoader::default()),
            crate::DomainConfig::default(),
        )
    };
    let domain = Arc::new(make_domain());
    let mut table = astersql_meta_model::TableInfo {
        ID: 101,
        DBID: 100,
        Sequence: Some(astersql_meta_model::SequenceInfo {
            Start: 10,
            Increment: 1,
            MinValue: 1,
            MaxValue: 1000,
            Cache: false,
            CacheValue: 1,
            Cycle: false,
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(domain.sequence_next_value(&table).unwrap(), 10);
    // A fresh Domain and allocator share the same canonical persisted water level.
    let second = make_domain();
    assert_eq!(second.sequence_next_value(&table).unwrap(), 11);
    let threads = (0..4)
        .map(|_| {
            let domain = domain.clone();
            let table = table.clone();
            std::thread::spawn(move || {
                (0..10)
                    .map(|_| domain.sequence_next_value(&table).unwrap())
                    .collect::<Vec<_>>()
            })
        })
        .collect::<Vec<_>>();
    let mut values = threads
        .into_iter()
        .flat_map(|t| t.join().unwrap())
        .collect::<Vec<_>>();
    values.sort_unstable();
    assert_eq!(values, (12..52).collect::<Vec<_>>());
    table.ID = 102;
    table.Sequence.as_mut().unwrap().Start = 1000;
    assert_eq!(domain.sequence_next_value(&table).unwrap(), 1000);
    assert!(matches!(
        domain.sequence_next_value(&table),
        Err(astersql_meta_autoid::AutoIdError::AutoIncrementReadFailed(
            _
        ))
    ));
    table.ID = 103;
    let seq = table.Sequence.as_mut().unwrap();
    seq.Start = -10;
    seq.Increment = -2;
    seq.MinValue = -12;
    seq.MaxValue = -1;
    assert_eq!(domain.sequence_next_value(&table).unwrap(), -10);
    assert_eq!(domain.sequence_next_value(&table).unwrap(), -12);
    assert!(domain.sequence_next_value(&table).is_err());
    table.ID = 104;
    table.Sequence.as_mut().unwrap().Cache = true;
    table.Sequence.as_mut().unwrap().CacheValue = 4;
    assert!(matches!(
        domain.sequence_next_value(&table),
        Err(astersql_meta_autoid::AutoIdError::NotImplemented(_))
    ));
    table.ID = 105;
    let seq = table.Sequence.as_mut().unwrap();
    seq.Start = 10;
    seq.Increment = 1;
    seq.MinValue = 1;
    seq.MaxValue = 1000;
    seq.Cache = false;
    let barrier = Arc::new(std::sync::Barrier::new(4));
    let threads = (0..4)
        .map(|_| {
            let domain = domain.clone();
            let table = table.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                domain.sequence_next_value(&table).unwrap()
            })
        })
        .collect::<Vec<_>>();
    let mut first_values = threads
        .into_iter()
        .map(|t| t.join().unwrap())
        .collect::<Vec<_>>();
    first_values.sort_unstable();
    assert_eq!(first_values, vec![10, 11, 12, 13]);
    table.Sequence = None;
    assert!(domain.sequence_next_value(&table).is_err());
}

#[test]
fn sequence_set_value_uses_canonical_store() {
    use std::sync::Arc;
    let storage = Arc::try_unwrap(
        astersql_store_mockstore_mockstorage::NewMockStorage(
            astersql_store_mockstore_mockstorage::KVStore::NewMemoryWithWallClockTSO(),
            None,
        )
        .unwrap(),
    )
    .unwrap_or_else(|_| panic!("mock storage has another owner"));
    let handle = Arc::new(crate::StorageHandle::new(storage));
    let make_domain = || {
        crate::Domain::new_with_storage_handle(
            handle.clone(),
            Arc::new(crate::KvInfoSchemaLoader::default()),
            crate::DomainConfig::default(),
        )
    };
    let domain = Arc::new(make_domain());
    let mut table = astersql_meta_model::TableInfo {
        ID: 101,
        DBID: 100,
        Sequence: Some(astersql_meta_model::SequenceInfo {
            Start: 10,
            Increment: 1,
            MinValue: 1,
            MaxValue: 1000,
            Cache: false,
            CacheValue: 1,
            Cycle: false,
            ..Default::default()
        }),
        ..Default::default()
    };

    assert_eq!(domain.sequence_set_value(&table, 40).unwrap(), 40);
    let second = make_domain();
    assert_eq!(second.sequence_next_value(&table).unwrap(), 41);
    assert_eq!(domain.sequence_set_value(&table, 20).unwrap(), 20);
    assert_eq!(second.sequence_next_value(&table).unwrap(), 21);
    for value in [0, 1001] {
        assert!(domain.sequence_set_value(&table, value).is_err());
    }
    assert_eq!(second.sequence_next_value(&table).unwrap(), 22);
    domain.sequence_set_value(&table, 1000).unwrap();
    assert!(second.sequence_next_value(&table).is_err());
    domain.sequence_set_value(&table, 1).unwrap();
    assert_eq!(second.sequence_next_value(&table).unwrap(), 2);
    // Uncalled resets are returned exactly once across separate Domain instances.
    domain
        .sequence_set_value_with_state(&table, 60, false)
        .unwrap();
    assert_eq!(second.sequence_next_value(&table).unwrap(), 60);
    assert_eq!(domain.sequence_next_value(&table).unwrap(), 61);
    domain
        .sequence_set_value_with_state(&table, 70, false)
        .unwrap();
    assert!(
        second
            .sequence_set_value_with_state(&table, 0, false)
            .is_err()
    );
    assert_eq!(second.sequence_next_value(&table).unwrap(), 70);
    domain
        .sequence_set_value_with_state(&table, 1000, false)
        .unwrap();
    assert_eq!(second.sequence_next_value(&table).unwrap(), 1000);
    assert!(second.sequence_next_value(&table).is_err());
    domain
        .sequence_set_value_with_state(&table, 1, false)
        .unwrap();
    assert_eq!(second.sequence_next_value(&table).unwrap(), 1);
    domain
        .sequence_set_value_with_state(&table, 80, false)
        .unwrap();
    domain.sequence_set_value(&table, 90).unwrap();
    assert_eq!(second.sequence_next_value(&table).unwrap(), 91);
    table.ID += 1;
    table.Sequence.as_mut().unwrap().Increment = 3;
    domain
        .sequence_set_value_with_state(&table, 20, false)
        .unwrap();
    assert_eq!(second.sequence_next_value(&table).unwrap(), 20);
    assert_eq!(second.sequence_next_value(&table).unwrap(), 23);
    domain.sequence_set_value(&table, 20).unwrap();
    assert_eq!(second.sequence_next_value(&table).unwrap(), 23);
    domain.sequence_set_value(&table, 5).unwrap();
    assert_eq!(second.sequence_next_value(&table).unwrap(), 8);
    table.ID += 1;
    let seq = table.Sequence.as_mut().unwrap();
    seq.Start = -10;
    seq.Increment = -3;
    seq.MinValue = -1000;
    seq.MaxValue = -1;
    domain
        .sequence_set_value_with_state(&table, -20, false)
        .unwrap();
    assert_eq!(second.sequence_next_value(&table).unwrap(), -20);
    assert_eq!(second.sequence_next_value(&table).unwrap(), -23);
    domain.sequence_set_value(&table, -20).unwrap();
    assert_eq!(second.sequence_next_value(&table).unwrap(), -23);
    domain.sequence_set_value(&table, -1).unwrap();
    assert_eq!(second.sequence_next_value(&table).unwrap(), -4);
    domain.sequence_set_value(&table, -1000).unwrap();
    assert!(second.sequence_next_value(&table).is_err());
    table.Sequence.as_mut().unwrap().Cycle = true;
    assert_eq!(second.sequence_next_value(&table).unwrap(), -1);
    // Distinct IDs and databases retain independent water levels.
    table.DBID += 1;
    assert_eq!(second.sequence_next_value(&table).unwrap(), -10);
    table.Sequence.as_mut().unwrap().MinValue = i64::MIN;
    table.Sequence.as_mut().unwrap().MaxValue = i64::MAX;
    table.Sequence.as_mut().unwrap().Cycle = false;
    domain
        .sequence_set_value_with_state(&table, i64::MIN, false)
        .unwrap();
    assert_eq!(second.sequence_next_value(&table).unwrap(), i64::MIN);
    assert!(second.sequence_next_value(&table).is_err());
    domain.sequence_set_value(&table, i64::MIN).unwrap();
    assert!(second.sequence_next_value(&table).is_err());
    table.Sequence.as_mut().unwrap().Increment = 3;
    domain
        .sequence_set_value_with_state(&table, i64::MAX, false)
        .unwrap();
    assert_eq!(second.sequence_next_value(&table).unwrap(), i64::MAX);
    assert!(second.sequence_next_value(&table).is_err());
    domain.sequence_set_value(&table, i64::MAX).unwrap();
    assert!(second.sequence_next_value(&table).is_err());
    table.Sequence.as_mut().unwrap().Cycle = true;
    assert_eq!(second.sequence_next_value(&table).unwrap(), i64::MIN);
    table.Sequence.as_mut().unwrap().Cache = true;
    table.Sequence.as_mut().unwrap().CacheValue = 4;
    assert_eq!(domain.sequence_set_value(&table, -20).unwrap(), -20);
    assert_eq!(second.sequence_reserve_range(&table, 4).unwrap(), (-17, -8));
    // A reserved range advances the shared water level, not just its first value.
    assert_eq!(domain.sequence_next_value(&table).unwrap(), -5);
    let seq = table.Sequence.as_mut().unwrap();
    seq.Increment = -3;
    seq.MinValue = -10;
    seq.MaxValue = -1;
    seq.Cycle = false;
    domain
        .sequence_set_value_with_state(&table, -8, false)
        .unwrap();
    assert_eq!(second.sequence_reserve_range(&table, 4).unwrap(), (-8, -8));
    assert!(domain.sequence_reserve_range(&table, 4).is_err());
    table.Sequence.as_mut().unwrap().Cycle = true;
    assert_eq!(domain.sequence_reserve_range(&table, 4).unwrap(), (-1, -10));
    table.Sequence.as_mut().unwrap().Increment = 1;
    table.Sequence.as_mut().unwrap().MinValue = 1;
    table.Sequence.as_mut().unwrap().MaxValue = 1000;
    domain
        .sequence_set_value_with_state(&table, 999, false)
        .unwrap();
    assert_eq!(
        second.sequence_reserve_range(&table, 3).unwrap(),
        (999, 1000)
    );
    assert_eq!(domain.sequence_reserve_range(&table, 3).unwrap(), (1, 3));
    table.Sequence = None;
    assert!(domain.sequence_set_value(&table, -20).is_err());
}

#[test]
fn test_domain_commit_94c5102() {
    use astersql_ddl_notifier as notifier;
    use astersql_ddl_schemaver::{Context, EtcdClient, MemoryEtcdClient};
    use astersql_mvservice::{
        server_maintainer::{Cancellation, ServerDiscovery, ServerInfo},
        service::MVMetricsReporter,
        task_handler::{MVTaskHandler, SessionPool},
    };
    use std::{
        collections::BTreeMap,
        sync::{Arc, mpsc},
        time::Duration,
    };

    struct Observer(mpsc::Sender<()>);
    impl SessionPool for Observer {}
    impl MVTaskHandler for Observer {}
    impl ServerDiscovery for Observer {
        fn get_server_info(&self) -> Result<ServerInfo, String> {
            Ok(ServerInfo {
                id: "local".into(),
                ..Default::default()
            })
        }
        fn get_all_server_info(
            &self,
            _: &Cancellation,
        ) -> Result<BTreeMap<String, ServerInfo>, String> {
            Ok(BTreeMap::from([("local".into(), self.get_server_info()?)]))
        }
    }
    impl MVMetricsReporter for Observer {
        fn observe_run_event(&self, event: &str) {
            if event == "fetch_meta_by_ddl" {
                let _ = self.0.send(());
            }
        }
    }

    let make_domain = || {
        let storage = Arc::try_unwrap(
            astersql_store_mockstore_mockstorage::NewMockStorage(
                astersql_store_mockstore_mockstorage::KVStore::NewMemoryWithWallClockTSO(),
                None,
            )
            .unwrap(),
        )
        .unwrap_or_else(|_| panic!("mock storage retained"));
        crate::Domain::new_mock(storage, Arc::new(crate::KvInfoSchemaLoader::default()))
    };
    let etcd = Arc::new(MemoryEtcdClient::default());
    let owner = make_domain();
    let peer = make_domain();
    assert!(owner.start_mv_service(None).is_err());
    let (owner_tx, owner_rx) = mpsc::channel();
    let (peer_tx, peer_rx) = mpsc::channel();
    for (domain, tx) in [(&owner, owner_tx), (&peer, peer_tx)] {
        domain.init().unwrap();
        let helper = Arc::new(Observer(tx));
        domain.register_mv_service(helper.clone(), helper).unwrap();
        domain.start_mv_service(Some(etcd.clone())).unwrap();
    }
    let timeout = Duration::from_secs(3);
    owner_rx.recv_timeout(timeout).unwrap();
    peer_rx.recv_timeout(timeout).unwrap();

    let store = notifier::OpenTableStore("mysql", astersql_meta_metadef::TiDBDDLNotifierTableName);
    let notifier = notifier::NewDDLNotifier(
        notifier::SessionPool::default(),
        store.clone(),
        Duration::from_millis(20),
    );
    owner.register_mv_service_ddl_handler(&notifier);
    notifier.OnBecomeOwner();
    let publish = |id, table| {
        notifier::PubSchemeChangeToStore(
            &notifier::Session::default(),
            id,
            -1,
            notifier::NewCreateTableEvent(Some(Box::new(table))),
            store.as_ref(),
        )
        .unwrap();
    };
    publish(1, astersql_meta_model::TableInfo::default());
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        etcd.Get(&Context::Background(), "/tidb/mvservice/ddl", false)
            .unwrap()
            .Kvs
            .is_empty()
    );
    while peer_rx.try_recv().is_ok() {}
    publish(
        2,
        astersql_meta_model::TableInfo {
            MaterializedView: Some(Default::default()),
            ..Default::default()
        },
    );
    peer_rx.recv_timeout(timeout).unwrap();
    assert_eq!(
        etcd.Get(&Context::Background(), "/tidb/mvservice/ddl", false)
            .unwrap()
            .Kvs
            .len(),
        1
    );
    notifier.OnRetireOwner();
    owner.close();
    peer.close();
    assert!(owner.get_mv_service().is_none());
    assert!(peer.get_mv_service().is_none());
}

#[test]
#[allow(non_snake_case)]
fn TestStatWorkRecoverFromPanic() {
    use astersql_metrics::metrics::{LabelDomain, PanicCounter};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    let storage = Arc::try_unwrap(
        astersql_store_mockstore_mockstorage::NewMockStorage(
            astersql_store_mockstore_mockstorage::KVStore::NewMemoryWithWallClockTSO(),
            None,
        )
        .unwrap(),
    )
    .unwrap_or_else(|_| panic!("mock storage retained"));
    let domain = Arc::new(crate::Domain::new_mock(
        storage,
        Arc::new(crate::KvInfoSchemaLoader::default()),
    ));
    domain.set_stats_lease(Duration::from_millis(10)).unwrap();
    domain.enable_stats_owner();
    domain.set_stats_updating(true);
    let counter = PanicCounter.with_label_values(&[LabelDomain]);
    let before = counter.get();
    let worker = domain.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let join = std::thread::spawn(move || {
        let missing = |kind| {
            tx.send(kind).unwrap();
            panic!("missing stats handle");
        };
        worker.gc_stats_worker(|| missing("gc"), || missing("memory"), || missing("health"));
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut ticks = Vec::new();
    while Instant::now() < deadline && !join.is_finished() {
        if let Ok(kind) = rx.recv_timeout(Duration::from_millis(10)) {
            ticks.push(kind);
        }
        if ticks.contains(&"gc")
            && ticks.contains(&"memory")
            && ticks.iter().filter(|&&k| k == "health").count() >= 5
            && counter.get() >= before + 4.0
        {
            break;
        }
    }
    let updating = domain.stats_updating();
    domain.close();
    join.join().unwrap();
    assert!(updating);
    assert!(ticks.contains(&"gc") && ticks.contains(&"memory"));
    assert!(ticks.iter().filter(|&&k| k == "health").count() >= 5);
    assert!(counter.get() >= before + 4.0);
    assert!(!domain.stats_updating());
}

#[test]
fn stats_components_share_domain_lease_and_latest_schema() {
    use std::sync::Arc;
    use std::time::Duration;
    let storage = Arc::try_unwrap(
        astersql_store_mockstore_mockstorage::NewMockStorage(
            astersql_store_mockstore_mockstorage::KVStore::NewMemoryWithWallClockTSO(),
            None,
        )
        .unwrap(),
    )
    .unwrap_or_else(|_| panic!("mock storage retained"));
    let domain = crate::Domain::new(
        storage,
        Arc::new(crate::KvInfoSchemaLoader::default()),
        crate::DomainConfig {
            stats_lease: Duration::from_secs(7),
            ..Default::default()
        },
    );
    let handle = domain.stats_handle();
    assert!(std::ptr::eq(domain.stats_lock(), domain.stats_lock()));
    let lease = handle.lock().unwrap().lease_getter();
    assert_eq!(lease.lease(), Duration::from_secs(7));
    domain.set_stats_lease(Duration::from_millis(12)).unwrap();
    assert_eq!(lease.lease(), Duration::from_millis(12));

    let mut schema = astersql_infoschema::infoSchema::new(10);
    for (id, name) in [(10, "mysql"), (11, "app")] {
        schema.add_schema(
            astersql_infoschema::DBInfo {
                id,
                name: astersql_infoschema::CiString::new(name),
                ..Default::default()
            },
            vec![],
        );
    }
    assert!(domain.info_cache().Insert(Arc::new(schema), 10));
    let mut handle = handle.lock().unwrap();
    for (id, database_id) in [(100, 10), (101, 11)] {
        let info = astersql_statistics_handle::TableInfo {
            id,
            database_id,
            ..Default::default()
        };
        assert!(handle.physical_table_stats(id, &info).pseudo);
    }
    assert!(handle.cache().get(100).is_none());
    assert!(handle.cache().get(101).unwrap().pseudo);
    assert_eq!(handle.system_database_id_cache_len_for_test(), 1);
    handle.clear();
    assert_eq!(handle.system_database_id_cache_len_for_test(), 0);
}
