// Copyright 2026 AsterSQL.
// Copyright 2020 PingCAP, Inc. Licensed under Apache-2.0.

//! Go `dump_test.go`.
//!
//! 这些测试主要覆盖 `dump.rs` 中最容易回归的编排逻辑，
//! 包括 Dumper 的关闭路径、GC 保护更新器的重试与取消、
//! 表元信息构建、表列举策略选择，以及若干兼容性辅助函数。

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::main_test::{app_logger, default_config_for_test};
use crate::util_for_test::new_mock_pd_client_for_gc;
use crate::*;

fn make_dumper(mut conf: Config) -> Dumper {
    // 单元测试统一关闭 HTTP 服务，避免端口绑定把结果变成环境相关。
    conf.StatusAddr.clear(); // avoid binding HTTP in unit tests
    let factory = conf.PromFactory.clone();
    let labels = conf.Labels.clone();
    let (tctx, cancel) = tcontext::Background().WithLogger(app_logger()).WithCancel();
    // 测试 helper 只组装最小可用 Dumper，不跑完整 NewDumper 初始化链。
    // 这让测试可以精确控制 DB、PD client 和配置副本的初始状态。
    Dumper {
        tctx,
        conf: Arc::new(conf),
        db: Some(DB::new()),
        ext_storage: None,
        metrics: std::sync::Arc::new(newMetrics(factory.as_ref(), &labels)),
        speedRecorder: std::sync::Arc::new(std::sync::Mutex::new(NewSpeedRecorder())),
        status: std::sync::Arc::new(std::sync::Mutex::new(DumpStatus::default())),
        totalTables: std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0)),
        cancel: Some(cancel),
        http: None,
        pd_client: None,
        tidb_keyspace_name: String::new(),
        tidb_keyspace_id: 0,
        tidb_use_keyspace_gc: false,
    }
}

#[test]
fn test_dump_exit() {
    // 关闭路径应当容忍“外部已经先 cancel 过一次”的情况。
    let mut conf = default_config_for_test();
    conf.StatusAddr.clear();
    conf.Logger = Some(app_logger());
    let mut d = make_dumper(conf);
    // Cancel then Close should be clean
    // 这里显式拿走 cancel handle，验证 Close 在缺少 handle 时仍是幂等的。
    if let Some(c) = d.cancel.take() {
        c.call();
    }
    // 不校验更多副作用，只要求关闭路径不报错。
    assert!(d.Close().is_ok());
}

#[test]
fn test_tidb_resolve_keyspace_meta_for_gc() {
    const QUERY: &str = "SELECT KEYSPACE_NAME, KEYSPACE_ID FROM information_schema.KEYSPACE_META;";
    struct Case {
        name: &'static str,
        keyspace_meta: Option<(&'static str, &'static str)>,
        query_error: Option<Error>,
        pd_addr: &'static str,
        nextgen: bool,
        expected_error: Option<&'static str>,
        expected_name: &'static str,
        expected_id: u32,
    }
    let cases = [
        Case {
            name: "premium_ok",
            keyspace_meta: Some(("ks1", "123")),
            query_error: None,
            pd_addr: "pd1:2379,pd2:2379",
            nextgen: false,
            expected_error: None,
            expected_name: "ks1",
            expected_id: 123,
        },
        Case {
            name: "premium_missing_pd_is_ok",
            keyspace_meta: Some(("ks1", "123")),
            query_error: None,
            pd_addr: "",
            nextgen: false,
            expected_error: None,
            expected_name: "ks1",
            expected_id: 123,
        },
        Case {
            name: "classical_ok",
            keyspace_meta: Some(("", "")),
            query_error: None,
            pd_addr: "",
            nextgen: false,
            expected_error: None,
            expected_name: "",
            expected_id: 0,
        },
        Case {
            name: "classical_with_pd_is_error",
            keyspace_meta: Some(("", "")),
            query_error: None,
            pd_addr: "pd1:2379",
            nextgen: false,
            expected_error: Some("classical cluster must not specify"),
            expected_name: "",
            expected_id: 0,
        },
        Case {
            name: "classical_no_keyspace_meta_table",
            keyspace_meta: None,
            query_error: Some(Error::with_mysql(MySQLError {
                Number: ErrNoSuchTable,
                Message: "Table 'information_schema.KEYSPACE_META' doesn't exist".into(),
            })),
            pd_addr: "",
            nextgen: false,
            expected_error: None,
            expected_name: "",
            expected_id: 0,
        },
        Case {
            name: "nextgen_keyspace_meta_error_is_fatal",
            keyspace_meta: None,
            query_error: Some(Error::with_mysql(MySQLError {
                Number: 1142,
                Message: "SELECT command denied for KEYSPACE_META".into(),
            })),
            pd_addr: "",
            nextgen: true,
            expected_error: Some("denied"),
            expected_name: "",
            expected_id: 0,
        },
        Case {
            name: "nextgen_no_keyspace_meta_table_is_error",
            keyspace_meta: None,
            query_error: Some(Error::with_mysql(MySQLError {
                Number: ErrNoSuchTable,
                Message: "Table 'information_schema.KEYSPACE_META' doesn't exist".into(),
            })),
            pd_addr: "",
            nextgen: true,
            expected_error: Some("KEYSPACE_META"),
            expected_name: "",
            expected_id: 0,
        },
    ];

    for case in cases {
        let mut conf = default_config_for_test();
        conf.StatusAddr.clear();
        conf.ServerInfo.ServerType = ServerType::ServerTypeTiDB;
        conf.ServerInfo.NextGen = case.nextgen;
        conf.PDAddr = case.pd_addr.into();
        let mut d = make_dumper(conf);
        let db = d.db.as_ref().unwrap();
        if let Some((name, id)) = case.keyspace_meta {
            db.seed_query(
                QUERY,
                vec!["KEYSPACE_NAME".into(), "KEYSPACE_ID".into()],
                vec![vec![
                    Some(name.as_bytes().to_vec()),
                    Some(id.as_bytes().to_vec()),
                ]],
            );
        }
        if let Some(error) = case.query_error {
            *db.fail_query.lock().unwrap() = Some(error);
        }

        let result = tidbResolveKeyspaceMetaForGC(&mut d);
        if let Some(expected) = case.expected_error {
            let error = result.expect_err(case.name);
            assert!(error.msg.contains(expected), "{}: {error}", case.name);
        } else {
            result.unwrap_or_else(|error| panic!("{}: {error}", case.name));
            assert_eq!(d.tidb_keyspace_name, case.expected_name, "{}", case.name);
            assert_eq!(d.tidb_keyspace_id, case.expected_id, "{}", case.name);
        }
    }
}

#[test]
fn test_parse_server_info_nextgen_for_keyspace_gc() {
    for (version, expected) in [
        ("8.0.11-TiDB-CLOUD.202603.0", true),
        (
            "Release Version: CLOUD.202603.5-1c7827b003-dirty\nEdition: Community",
            true,
        ),
        ("5.7.25-TiDB-v4.0.0-alpha-1263-g635f2e1af", false),
        ("8.0.11-TiDB-X-CLOUD.202603.0", false),
    ] {
        assert_eq!(ParseServerInfo(version).NextGen, expected, "{version:?}");
    }
}

#[test]
fn test_resolve_keyspace_meta_gc_api_choice() {
    const QUERY: &str = "SELECT KEYSPACE_NAME, KEYSPACE_ID FROM information_schema.KEYSPACE_META;";
    for (name, pd_addr, expected_error, expect_client, expect_keyspace_gc) in [
        ("premium_with_pd", "pd1:2379", None, true, true),
        ("premium_without_pd", "", None, false, false),
        (
            "premium_malformed_pd",
            " , ",
            Some("invalid --pd"),
            false,
            false,
        ),
    ] {
        let mut conf = default_config_for_test();
        conf.StatusAddr.clear();
        conf.ServerInfo.ServerType = ServerType::ServerTypeTiDB;
        conf.PDAddr = pd_addr.into();
        let mut d = make_dumper(conf);
        d.db.as_ref().unwrap().seed_query(
            QUERY,
            vec!["KEYSPACE_NAME".into(), "KEYSPACE_ID".into()],
            vec![vec![Some(b"ks1".to_vec()), Some(b"42".to_vec())]],
        );
        tidbResolveKeyspaceMetaForGC(&mut d).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(d.tidb_keyspace_name, "ks1", "{name}");
        assert_eq!(d.tidb_keyspace_id, 42, "{name}");

        let result = tidbSetPDClientForGC(&mut d);
        if let Some(expected) = expected_error {
            let error = result.expect_err(name);
            assert!(error.msg.contains(expected), "{name}: {error}");
        } else {
            result.unwrap_or_else(|error| panic!("{name}: {error}"));
        }
        assert_eq!(d.pd_client.is_some(), expect_client, "{name}");
        assert_eq!(d.tidb_use_keyspace_gc, expect_keyspace_gc, "{name}");
        if expect_keyspace_gc {
            let client = d.pd_client.as_ref().unwrap();
            assert_eq!(client.endpoints, ["pd1:2379"], "{name}");
            assert_eq!(
                client.api_context_keyspace.as_deref(),
                Some("ks1"),
                "{name}"
            );
        }
    }
}

#[test]
fn test_pd_security_option_for_gc() {
    // cluster 级证书优先级应高于通用 Security 字段。
    let mut conf = default_config_for_test();
    conf.ClusterSSLCA = "cluster-ca".into();
    conf.Security.CAPath = "sec-ca".into();
    conf.ClusterSSLCert = "cluster-cert".into();
    conf.Security.CertPath = "sec-cert".into();
    conf.ClusterSSLKey = "cluster-key".into();
    conf.Security.KeyPath = "sec-key".into();
    let opt = pdSecurityOptionForGC(&conf);
    assert_eq!(opt.CAPath, "cluster-ca");
    assert_eq!(opt.CertPath, "cluster-cert");
    assert_eq!(opt.KeyPath, "cluster-key");

    // 当 cluster-ssl-* 为空时，应回落到通用 Security 路径。
    conf.ClusterSSLCA.clear();
    conf.ClusterSSLCert.clear();
    conf.ClusterSSLKey.clear();
    let opt = pdSecurityOptionForGC(&conf);
    // 回退只测 CA 足够，因为 cert/key 的优先级逻辑完全相同。
    assert_eq!(opt.CAPath, "sec-ca");
}

#[test]
fn test_parse_cluster_ssl_flags() {
    // 目前 parse 逻辑只是透传，这个测试锁住最小接口契约。
    // 未来如果这里增加存在性或格式校验，测试也会及时暴露接口变化。
    let (ca, cert, key) = parseClusterSSLFlags("a", "b", "c").unwrap();
    assert_eq!((ca, cert, key), ("a".into(), "b".into(), "c".into()));
}

#[test]
fn test_update_service_safe_point_retry_and_cancel() {
    // safepoint 更新器要能在临时错误下重试，并在 cancel 后干净退出。
    let (tctx, cancel) = tcontext::Background().WithLogger(app_logger()).WithCancel();
    let mock_pd = new_mock_pd_client_for_gc();
    *mock_pd.update_safe_point_err.lock().unwrap() = Some(errors_new("temp"));
    let pd = mock_pd.clone();
    let tctx2 = tctx.clone();
    // 后台线程模拟真实的长期续租过程。
    let h = thread::spawn(move || updateServiceSafePoint(&tctx2, &pd, 2, 100));
    thread::sleep(Duration::from_millis(50));
    // 这里的 cancel 是唯一退出条件，测试重点是 updater 是否及时响应。
    cancel.call();
    h.join().unwrap();
}

#[test]
fn test_update_keyspace_gc_barrier_retry_and_cancel() {
    // keyspace barrier 路径与普通 safepoint 类似，但走的是另一套 PD API。
    let (tctx, cancel) = tcontext::Background().WithLogger(app_logger()).WithCancel();
    let mock_pd = new_mock_pd_client_for_gc();
    *mock_pd.gc_states_client.set_barrier_err.lock().unwrap() = Some(errors_new("temp"));
    let pd = mock_pd.clone();
    let tctx2 = tctx.clone();
    let h = thread::spawn(move || updateKeyspaceGCBarrier(&tctx2, &pd, 1, 2, 100));
    thread::sleep(Duration::from_millis(50));
    // 若 join 卡住，通常说明 barrier 路径没有正确检查 Done 信号。
    cancel.call();
    h.join().unwrap();
}

#[test]
fn test_update_service_safe_point_snapshot_zero() {
    // snapshot_ts=0 still keeps the protection updater alive until cancellation.
    let (tctx, cancel) = tcontext::Background().WithLogger(app_logger()).WithCancel();
    let mock_pd = new_mock_pd_client_for_gc();
    let pd = mock_pd.clone();
    let tctx2 = tctx.clone();
    let h = thread::spawn(move || updateServiceSafePoint(&tctx2, &pd, 2, 0));
    thread::sleep(Duration::from_millis(30));
    cancel.call();
    h.join().unwrap();
    // 至少调用过一次 update，证明不是在进入循环前就提前返回。
    // 同时也证明 snapshot=0 分支并不是一个纯空操作。
    assert!(
        mock_pd
            .update_safe_point_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            >= 1
    );
}

#[test]
fn test_update_keyspace_gc_barrier_snapshot_zero() {
    // barrier updater likewise remains active until cancellation.
    let (tctx, cancel) = tcontext::Background().WithLogger(app_logger()).WithCancel();
    let mock_pd = new_mock_pd_client_for_gc();
    let pd = mock_pd.clone();
    let tctx2 = tctx.clone();
    let h = thread::spawn(move || updateKeyspaceGCBarrier(&tctx2, &pd, 1, 2, 0));
    thread::sleep(Duration::from_millis(30));
    cancel.call();
    h.join().unwrap();
    // set_calls 至少为 1，表示 barrier API 确实被触发过。
    // 这样才能证明 snapshot=0 只是缩短生命周期，而不是完全跳过更新。
    assert!(
        mock_pd
            .gc_states_client
            .set_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            >= 1
    );
}

#[test]
fn test_update_keyspace_gc_barrier_cancel_during_retry() {
    // 如果 barrier 设置持续报错，cancel 仍应让后台线程及时结束。
    let (tctx, cancel) = tcontext::Background().WithLogger(app_logger()).WithCancel();
    let mock_pd = new_mock_pd_client_for_gc();
    *mock_pd.gc_states_client.set_barrier_err.lock().unwrap() = Some(errors_new("temp"));
    let pd = mock_pd.clone();
    let tctx2 = tctx.clone();
    let h = thread::spawn(move || updateKeyspaceGCBarrier(&tctx2, &pd, 99, 2, 500));
    thread::sleep(Duration::from_millis(30));
    // keyspace id 取 99 只是为了区别普通路径，不影响测试语义。
    cancel.call();
    h.join().unwrap();
}

#[test]
fn test_update_service_safe_point_cancel_during_retry() {
    // 与上一个用例对称，验证普通 safepoint 路径的取消响应性。
    let (tctx, cancel) = tcontext::Background().WithLogger(app_logger()).WithCancel();
    let mock_pd = new_mock_pd_client_for_gc();
    *mock_pd.update_safe_point_err.lock().unwrap() = Some(errors_new("temp"));
    let pd = mock_pd.clone();
    let tctx2 = tctx.clone();
    let h = thread::spawn(move || updateServiceSafePoint(&tctx2, &pd, 2, 500));
    thread::sleep(Duration::from_millis(30));
    // 这个用例和 barrier 版本一起覆盖两套 updater 包装函数。
    cancel.call();
    h.join().unwrap();
}

#[test]
fn test_dump_table_meta() {
    // 这里用最小 SHOW COLUMNS 响应验证 tableMeta 能正确带出库名和表名。
    let tctx = tcontext::Background().WithLogger(app_logger());
    let db = DB::new();
    let conn = db.Conn().unwrap();
    let mut base = newBaseConn(conn.clone(), true, None);
    let conf = default_config_for_test();
    conn.seed_query(
        "SHOW COLUMNS FROM `db`.`t`",
        vec![
            "Field".into(),
            "Type".into(),
            "Null".into(),
            "Key".into(),
            "Default".into(),
            "Extra".into(),
        ],
        vec![vec![
            Some(b"id".to_vec()),
            Some(b"int".to_vec()),
            Some(b"NO".to_vec()),
            Some(b"PRI".to_vec()),
            None,
            Some(b"".to_vec()),
        ]],
    );
    conn.seed_query(
        "SELECT `id` FROM `db`.`t` LIMIT 1",
        vec!["id".into()],
        vec![vec![Some(b"1".to_vec())]],
    );
    conn.seed_query(
        "SHOW CREATE TABLE `db`.`t`",
        vec!["Table".into(), "Create Table".into()],
        vec![vec![
            Some(b"t".to_vec()),
            Some(b"CREATE TABLE `t` (`id` int)".to_vec()),
        ]],
    );
    let table = TableInfo {
        Name: "t".into(),
        AvgRowLength: 1,
        Type: TableType::TableTypeBase,
    };
    // 测试重点不是列类型细节，而是构造流程能跑通并返回基础元信息。
    let meta = dumpTableMeta(&tctx, &conf, &mut base, "db", &table).unwrap();
    // 只核对最核心的标识字段，避免与未完全实现的附加元数据耦合。
    assert_eq!(meta.DatabaseName(), "db");
    assert_eq!(meta.TableName(), "t");
    assert_eq!(meta.ColumnCount(), 1);
    assert_eq!(meta.ShowCreateTable(), "CREATE TABLE `t` (`id` int)");
}

#[test]
fn test_get_list_table_type_by_conf() {
    // Go defaults to SHOW TABLE STATUS, and only consistency-sensitive paths override it.
    let mut conf = default_config_for_test();
    conf.ServerInfo.ServerType = ServerType::ServerTypeTiDB;
    conf.Consistency = ConsistencyTypeNone.into();
    assert_eq!(
        getListTableTypeByConf(&conf),
        listTableType::listTableByShowTableStatus
    );
    conf.Consistency = ConsistencyTypeLock.into();
    assert_eq!(
        getListTableTypeByConf(&conf),
        listTableType::listTableByInfoSchema
    );
    conf.ServerInfo = ParseServerInfo("8.0.3");
    conf.Consistency = ConsistencyTypeFlush.into();
    assert_eq!(
        getListTableTypeByConf(&conf),
        listTableType::listTableByShowFullTables
    );
    conf.ServerInfo = ParseServerInfo("5.7.25");
    // 老版本/普通版本 MySQL 最终回落到 SHOW TABLE STATUS 路径。
    assert_eq!(
        getListTableTypeByConf(&conf),
        listTableType::listTableByShowTableStatus
    );
}

#[test]
fn test_can_rebuild_conn_matches_go_consistency_matrix() {
    assert!(canRebuildConn(ConsistencyTypeFlush, false));
    assert!(!canRebuildConn(ConsistencyTypeFlush, true));
    assert!(canRebuildConn(ConsistencyTypeSnapshot, true));
    assert!(canRebuildConn(ConsistencyTypeNone, true));
    assert!(!canRebuildConn(ConsistencyTypeAuto, false));
}

#[test]
fn test_validate_resolved_consistency_rejects_snapshot_option_outside_snapshot_mode() {
    let mut conf = default_config_for_test();
    conf.Consistency = ConsistencyTypeNone.into();
    conf.Snapshot = "12345".into();
    let mut d = make_dumper(conf);
    let err = validateResolveAutoConsistency(&mut d).unwrap_err();
    assert!(err.msg.contains("can't specify --snapshot"));
}

#[test]
fn test_resolve_auto_consistency_unknown_server_uses_none() {
    let mut conf = default_config_for_test();
    conf.Consistency = ConsistencyTypeAuto.into();
    conf.ServerInfo.ServerType = ServerType::ServerTypeUnknown;
    let mut d = make_dumper(conf);
    resolveAutoConsistency(&mut d).unwrap();
    assert_eq!(d.conf.Consistency, ConsistencyTypeNone);
}

#[test]
fn TestResolveAutoConsistencyFallback() {
    const FTWRL: &str = "FLUSH TABLES WITH READ LOCK";
    let mut conf = default_config_for_test();
    conf.Consistency = ConsistencyTypeAuto.into();
    conf.ServerInfo.ServerType = ServerType::ServerTypeMySQL;
    conf.Tables.AppendTables("db", &["t".into()], &[1]);
    let mut d = make_dumper(conf);
    let db = d.db.as_ref().unwrap().clone();
    let response_delay = Duration::from_secs(6);
    db.delay_next_exec(FTWRL, response_delay);

    let start = std::time::Instant::now();
    resolveAutoConsistency(&mut d).unwrap();
    let elapsed = start.elapsed();
    assert_eq!(d.conf.Consistency, ConsistencyTypeLock);
    assert!(
        elapsed >= Duration::from_secs(5) && elapsed < response_delay,
        "{elapsed:?}"
    );
    assert!(!d.tctx.Done());
    assert_eq!(
        *db.activity.lock().unwrap(),
        [(1, FTWRL.to_string()), (1, "UNLOCK TABLES".to_string())]
    );

    let mut controller = NewConsistencyController(&d.conf, &db).unwrap();
    controller.Setup(&d.tctx).unwrap();
    controller.TearDown().unwrap();
    assert_eq!(
        &db.activity.lock().unwrap()[2..],
        [
            (2, "LOCK TABLES `db`.`t` READ".to_string()),
            (2, "UNLOCK TABLES".to_string())
        ]
    );
}

#[test]
fn test_resolve_auto_consistency_probe_error_uses_lock() {
    let mut conf = default_config_for_test();
    conf.Consistency = ConsistencyTypeAuto.into();
    conf.ServerInfo.ServerType = ServerType::ServerTypeMariaDB;
    let mut d = make_dumper(conf);
    let db = d.db.as_ref().unwrap().clone();
    db.fail_queue
        .lock()
        .unwrap()
        .push_back(errors_new("FTWRL denied"));

    resolveAutoConsistency(&mut d).unwrap();
    assert_eq!(d.conf.Consistency, ConsistencyTypeLock);
    assert_eq!(
        *db.activity.lock().unwrap(),
        [
            (1, "FLUSH TABLES WITH READ LOCK".to_string()),
            (1, "UNLOCK TABLES".to_string()),
        ]
    );
}

#[test]
fn test_resolve_auto_consistency_connection_error_is_fatal() {
    let mut conf = default_config_for_test();
    conf.Consistency = ConsistencyTypeAuto.into();
    conf.ServerInfo.ServerType = ServerType::ServerTypeMySQL;
    let mut d = make_dumper(conf);
    let db = d.db.as_ref().unwrap().clone();
    db.Close().unwrap();

    let err = resolveAutoConsistency(&mut d).unwrap_err();
    assert_eq!(
        err.msg,
        "failed to get connection from db pool after 5 seconds"
    );
    assert_eq!(d.conf.Consistency, ConsistencyTypeFlush);
    assert!(db.activity.lock().unwrap().is_empty());
}

#[test]
fn test_adjust_database_collation() {
    // 当前最小实现下，宽松模式不改写数据库级 CREATE SQL。
    let tctx = tcontext::Background().WithLogger(app_logger());
    let sql = "CREATE DATABASE `db` DEFAULT CHARACTER SET utf8";
    let out = adjustDatabaseCollation(
        &tctx,
        LooseCollationCompatible,
        sql,
        &std::collections::HashMap::new(),
    )
    .unwrap();
    // 宽松模式下透传原 SQL，是当前最小实现的明确契约。
    assert_eq!(out, sql);
}

#[test]
fn test_adjust_table_collation() {
    // 表级 collation helper 目前同样是透传，这里锁住该行为。
    let tctx = tcontext::Background().WithLogger(app_logger());
    let sql = "CREATE TABLE t(a int)";
    let out = adjustTableCollation(
        &tctx,
        LooseCollationCompatible,
        sql,
        &std::collections::HashMap::new(),
    )
    .unwrap();
    // 表级 helper 与数据库级 helper 一样，当前都不改写输入 SQL。
    assert_eq!(out, sql);
}

#[test]
fn test_unregister_metrics() {
    // register/unregister 组合至少应可重复执行而不 panic。
    // 该测试不检查 registry 内部状态，只锁定生命周期调用可顺利完成。
    let mut conf = default_config_for_test();
    conf.StatusAddr.clear();
    let mut d = make_dumper(conf);
    d.metrics.registerTo(d.conf.PromRegistry.as_ref());
    d.metrics.unregisterFrom(d.conf.PromRegistry.as_ref());
}

#[test]
fn test_set_default_session_params() {
    // TiDB >= 6.2 with TiKV enables paging unless the user supplied a value.
    let mut params = std::collections::HashMap::new();
    let si = ServerInfo {
        ServerType: ServerType::ServerTypeTiDB,
        ServerVersion: Some(parse_semver("6.2.0")),
        HasTiKV: true,
        NextGen: false,
    };
    setDefaultSessionParams(&si, &mut params);
    assert_eq!(
        params.get("tidb_enable_paging").map(|s| s.as_str()),
        Some("ON")
    );
    params.insert("tidb_enable_paging".into(), "OFF".into());
    setDefaultSessionParams(&si, &mut params);
    assert_eq!(
        params.get("tidb_enable_paging").map(String::as_str),
        Some("OFF")
    );
}

#[test]
fn test_set_session_params() {
    // 再从 Dumper 路径验证一次，确保配置副本替换流程同样生效。
    // 这个用例和上一个 helper 用例一起形成“底层 + 上层”双保险。
    let mut conf = default_config_for_test();
    conf.StatusAddr.clear();
    conf.ServerInfo = ServerInfo {
        ServerType: ServerType::ServerTypeTiDB,
        ServerVersion: Some(parse_semver("6.2.0")),
        HasTiKV: true,
        NextGen: false,
    };
    let mut d = make_dumper(conf);
    setSessionParam(&mut d).unwrap();
    // 最终值应写回 `d.conf.SessionParams`，而不是仅停留在临时副本里。
    // 这也间接验证了 `clone_for_mutate + Arc 替换` 的配置更新模式。
    assert_eq!(
        d.conf
            .SessionParams
            .get("tidb_enable_paging")
            .map(|s| s.as_str()),
        Some("ON")
    );
}

#[test]
fn test_manual_gc_lifetime_warning_initialization() {
    for (server_type, has_pd, expected) in [
        (ServerType::ServerTypeTiDB, false, true),
        (ServerType::ServerTypeTiDB, true, false),
        (ServerType::ServerTypeMySQL, false, false),
        (ServerType::ServerTypeMariaDB, false, false),
        (ServerType::ServerTypeUnknown, false, false),
    ] {
        let mut conf = default_config_for_test();
        conf.ServerInfo.ServerType = server_type;
        let logger = Logger {
            Logger: astersql_dumpling_log::ZapLogger::capture(astersql_dumpling_log::Level::Warn),
        };
        let mut d = make_dumper(conf);
        d.tctx = d.tctx.WithLogger(logger.clone());
        if has_pd {
            d.pd_client = Some(PdClient::new_mock());
        }
        // Exercise the real initialization step used by NewDumper.
        runSteps(&mut d, &[setSessionParam]).unwrap();
        let entries = logger.entries();
        assert_eq!(
            entries.len(),
            usize::from(expected),
            "{server_type:?}, PD={has_pd}"
        );
        if expected {
            let message = concat!(
                "If the amount of data to dump is large (more than 60 GB or expected to take more than 10 minutes),\n",
                "consider increasing tidb_gc_life_time to prevent historical data from being collected during the dump.\n",
                "Before dumping, record the current value with `SELECT @@GLOBAL.tidb_gc_life_time;`,\n",
                "then run `SET GLOBAL tidb_gc_life_time = '720h';`.\n",
                "After dumping, restore tidb_gc_life_time to the recorded value.\n",
            );
            assert_eq!(entries[0], format!("[WARN] {message}"));
            assert!(!entries[0].contains("mysql.tidb"));
            assert!(!entries[0].contains("'10m'"));
        }
        d.Close().unwrap();
    }
}

fn projection_rows(columns: &[(&str, &str)], data: Vec<Vec<Option<Vec<u8>>>>) -> Rows {
    let mut rows = Rows::new(
        columns.iter().map(|(name, _)| name.to_string()).collect(),
        data,
    );
    for (column, (_, typ)) in rows.col_types.iter_mut().zip(columns) {
        column.database_type_name = typ.to_string();
    }
    rows
}

fn seed_writable_columns(conn: &Conn, columns: &[(&str, &str)]) {
    conn.seed_query(
        "SHOW COLUMNS FROM `db`.`t`",
        vec!["Field".into(), "Extra".into()],
        columns
            .iter()
            .map(|(name, extra)| {
                vec![
                    Some(name.as_bytes().to_vec()),
                    Some(extra.as_bytes().to_vec()),
                ]
            })
            .collect(),
    );
}

fn projection_table(typ: TableType) -> TableInfo {
    TableInfo {
        Name: "t".into(),
        AvgRowLength: 100,
        Type: typ,
    }
}

fn projection_config(rules: &[&str]) -> Config {
    let mut conf = DefaultConfig();
    conf.NoSchemas = true;
    conf.Tables.insert(
        "db".into(),
        vec![projection_table(TableType::TableTypeBase)],
    );
    if !rules.is_empty() {
        conf.columnFilter = parseColumnFilterArgs(
            &rules.iter().map(|r| r.to_string()).collect::<Vec<_>>(),
            false,
        )
        .unwrap();
    }
    conf
}

#[test]
fn column_projection_split_source_columns_survive_cached_filter_mutation() {
    let mut conf = projection_config(&[r#"{matcher=["db.t"],columns=["name"]}"#]);
    let conn = Conn::new();
    seed_writable_columns(&conn, &[("id", ""), ("name", "")]);
    conn.seed_rows(
        "SELECT `id`,`name` FROM `db`.`t` LIMIT 1",
        projection_rows(
            &[("id", "INT"), ("name", "VARCHAR")],
            vec![vec![Some(b"1".to_vec()), Some(b"alice".to_vec())]],
        ),
    );
    let tctx = tcontext::Background();
    let mut base = newBaseConn(conn.clone(), false, None);
    prepareColumnProjection(&tctx, &mut conf, &mut base).unwrap();
    conf.columnFilter =
        parseColumnFilterArgs(&[r#"{matcher=["db.t"],columns=["missing"]}"#.into()], false)
            .unwrap();
    let meta = dumpTableMeta(
        &tctx,
        &conf,
        &mut base,
        "db",
        &projection_table(TableType::TableTypeBase),
    )
    .unwrap();
    assert_eq!(meta.SelectedField(), "`name`");
    assert_eq!(meta.SelectedLen(), 1);
    assert_eq!(meta.ColumnNames(), vec!["name"]);
    assert_eq!(meta.ColumnTypes(), vec!["VARCHAR"]);
    assert_eq!(tableSourceColumnNames(meta.as_ref()), vec!["id", "name"]);
    assert_eq!(
        tableSourceColumnTypes(meta.as_ref()),
        vec!["INT", "VARCHAR"]
    );
    conn.seed_query(
        "SHOW INDEX FROM `db`.`t`",
        vec![
            "NON_UNIQUE".into(),
            "SEQ_IN_INDEX".into(),
            "KEY_NAME".into(),
            "COLUMN_NAME".into(),
            "CARDINALITY".into(),
        ],
        vec![vec![
            Some(b"0".to_vec()),
            Some(b"1".to_vec()),
            Some(b"PRIMARY".to_vec()),
            Some(b"id".to_vec()),
            Some(b"1".to_vec()),
        ]],
    );
    assert_eq!(
        getNumericIndex(&tctx, &mut base, meta.as_ref()).unwrap(),
        "id"
    );
    conn.seed_query(
        "SHOW INDEX FROM `db`.`t`",
        vec!["KEY_NAME".into(), "COLUMN_NAME".into()],
        vec![vec![Some(b"PRIMARY".to_vec()), Some(b"id".to_vec())]],
    );
    assert_eq!(
        GetPrimaryKeyAndColumnTypes(&tctx, &mut base, meta.as_ref()).unwrap(),
        (vec!["id".into()], vec!["INT".into()])
    );
}

#[test]
fn column_projection_empty_rows_preserve_driver_metadata() {
    let mut conf = projection_config(&[]);
    let conn = Conn::new();
    seed_writable_columns(&conn, &[("id", ""), ("task_id", "")]);
    conn.seed_rows(
        "SELECT `id`,`task_id` FROM `db`.`t` LIMIT 1",
        projection_rows(&[("id", "BIGINT"), ("task_id", "BIGINT")], vec![]),
    );
    let mut base = newBaseConn(conn, false, None);
    let tctx = tcontext::Background();
    prepareColumnProjection(&tctx, &mut conf, &mut base).unwrap();
    let meta = dumpTableMeta(
        &tctx,
        &conf,
        &mut base,
        "db",
        &projection_table(TableType::TableTypeBase),
    )
    .unwrap();
    assert_eq!(meta.SelectedField(), "*");
    assert_eq!(meta.SelectedLen(), 2);
    assert_eq!(meta.ColumnNames(), vec!["id", "task_id"]);
    assert_eq!(meta.ColumnTypes(), vec!["BIGINT", "BIGINT"]);
    assert_eq!(tableSourceColumnNames(meta.as_ref()), meta.ColumnNames());
}

#[test]
fn column_projection_complete_insert_quotes_and_generated_columns() {
    for (complete, columns, expected, names) in [
        (
            false,
            vec![("id", ""), ("name", "")],
            "*",
            vec!["id", "name"],
        ),
        (
            true,
            vec![("id", ""), ("name", ""), ("quo`te", "")],
            "`id`,`name`,`quo``te`",
            vec!["id", "name", "quo`te"],
        ),
        (
            false,
            vec![("id", ""), ("generated", "VIRTUAL GENERATED")],
            "`id`",
            vec!["id"],
        ),
        (
            false,
            vec![("id", ""), ("generated", "STORED GENERATED")],
            "`id`",
            vec!["id"],
        ),
    ] {
        let mut conf = projection_config(&[]);
        conf.CompleteInsert = complete;
        let conn = Conn::new();
        seed_writable_columns(&conn, &columns);
        let fields =
            columnNamesToSelectFields(&names.iter().map(|n| n.to_string()).collect::<Vec<_>>())
                .join(",");
        conn.seed_rows(
            &format!("SELECT {fields} FROM `db`.`t` LIMIT 1"),
            projection_rows(
                &names.iter().map(|n| (*n, "INT")).collect::<Vec<_>>(),
                vec![names.iter().map(|_| Some(b"1".to_vec())).collect()],
            ),
        );
        let mut base = newBaseConn(conn, false, None);
        prepareColumnProjection(&tcontext::Background(), &mut conf, &mut base).unwrap();
        let meta = dumpTableMeta(
            &tcontext::Background(),
            &conf,
            &mut base,
            "db",
            &projection_table(TableType::TableTypeBase),
        )
        .unwrap();
        assert_eq!(meta.SelectedField(), expected);
        assert_eq!(meta.ColumnNames(), names);
        assert_eq!(meta.ColumnCount() as usize, names.len());
        assert_eq!(meta.SelectedLen() as usize, names.len());
    }
}

#[test]
fn column_projection_generated_only_and_empty_selection_are_distinct() {
    for filtered in [false, true] {
        let rules = if filtered {
            vec![r#"{matcher=["db.t"],columns=["*"]}"#]
        } else {
            vec![]
        };
        let mut conf = projection_config(&rules);
        let conn = Conn::new();
        seed_writable_columns(&conn, &[("generated", "VIRTUAL GENERATED")]);
        let mut base = newBaseConn(conn, false, None);
        let result = prepareColumnProjection(&tcontext::Background(), &mut conf, &mut base);
        if filtered {
            assert!(
                result
                    .unwrap_err()
                    .msg
                    .contains("selects no writable columns")
            );
        } else {
            result.unwrap();
            let meta = dumpTableMeta(
                &tcontext::Background(),
                &conf,
                &mut base,
                "db",
                &projection_table(TableType::TableTypeBase),
            )
            .unwrap();
            assert_eq!(meta.SelectedField(), "");
            assert_eq!(meta.SelectedLen(), 0);
            assert!(meta.ColumnNames().is_empty());
            assert!(tableSourceColumnNames(meta.as_ref()).is_empty());
        }
    }
    let mut conf = projection_config(&[r#"{matcher=["db.t"],columns=["missing"]}"#]);
    let conn = Conn::new();
    seed_writable_columns(&conn, &[("id", "")]);
    let mut base = newBaseConn(conn, false, None);
    assert!(
        prepareColumnProjection(&tcontext::Background(), &mut conf, &mut base)
            .unwrap_err()
            .msg
            .contains("selects no writable columns")
    );
}

#[test]
fn column_projection_views_sequences_and_missing_cache() {
    let mut conf = projection_config(&[r#"{matcher=["db.*"],columns=["missing"]}"#]);
    let mut base = newBaseConn(Conn::new(), false, None);
    for typ in [TableType::TableTypeView, TableType::TableTypeSequence] {
        conf.Tables.insert("db".into(), vec![projection_table(typ)]);
        prepareColumnProjection(&tcontext::Background(), &mut conf, &mut base).unwrap();
        let meta = dumpTableMeta(
            &tcontext::Background(),
            &conf,
            &mut base,
            "db",
            &projection_table(typ),
        )
        .unwrap();
        assert_eq!(meta.SelectedLen(), 0);
        assert_eq!(meta.SelectedField(), "");
    }
    conf.columnProjection.clear();
    let error = dumpTableMeta(
        &tcontext::Background(),
        &conf,
        &mut base,
        "d`b",
        &projection_table(TableType::TableTypeBase),
    )
    .err()
    .unwrap();
    assert_eq!(error.msg, "missing column projection for table `d``b`.`t`");
}

#[test]
fn column_projection_table_meta_all_server_types_and_runtime_sql_guard() {
    for server in [
        ServerType::ServerTypeUnknown,
        ServerType::ServerTypeMySQL,
        ServerType::ServerTypeTiDB,
        ServerType::ServerTypeMariaDB,
    ] {
        let mut conf = projection_config(&[]);
        conf.ServerInfo.ServerType = server;
        let conn = Conn::new();
        seed_writable_columns(&conn, &[("id", "")]);
        conn.seed_rows(
            "SELECT `id` FROM `db`.`t` LIMIT 1",
            projection_rows(&[("id", "INT")], vec![vec![Some(b"1".to_vec())]]),
        );
        let mut base = newBaseConn(conn, false, None);
        let meta = dumpTableMeta(
            &tcontext::Background(),
            &conf,
            &mut base,
            "db",
            &projection_table(TableType::TableTypeBase),
        )
        .unwrap();
        assert_eq!(meta.DatabaseName(), "db");
        assert_eq!(meta.TableName(), "t");
        assert_eq!(meta.SelectedField(), "*");
        assert_eq!(meta.SelectedLen(), 1);
        assert_eq!(
            meta.HasImplicitRowID(),
            server == ServerType::ServerTypeTiDB
        );
    }
    let mut conf = projection_config(&[r#"{matcher=["*.*"],columns=["*"]}"#]);
    conf.SQL = "select 1".into();
    let mut dumper = make_dumper(conf);
    assert!(
        dumper
            .Dump()
            .unwrap_err()
            .msg
            .contains("both --sql and --column-filter-file")
    );
}

#[test]
fn column_projection_csv_export_excludes_secret_values() {
    struct Output(Vec<u8>);
    impl ObjectWriter for Output {
        fn Write(&mut self, bytes: &[u8]) -> Result<usize> {
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn Close(&mut self) -> Result<()> {
            Ok(())
        }
    }
    for file in [false, true] {
        let mut conf = projection_config(&[]);
        conf.FileType = "csv".into();
        let path =
            std::env::temp_dir().join(format!("column-filter-export-{}.toml", std::process::id()));
        if file {
            std::fs::write(
                &path,
                "[[filters]]\nmatcher=['db.t']\ncolumns=['id','name']",
            )
            .unwrap();
            conf.parseColumnFilterOptions(&[], path.to_str().unwrap(), false)
                .unwrap();
            std::fs::remove_file(path).unwrap();
        } else {
            conf.parseColumnFilterOptions(
                &[r#"{matcher=["db.t"],columns=["*","!secret"]}"#.into()],
                "",
                false,
            )
            .unwrap();
        }
        let conn = Conn::new();
        seed_writable_columns(&conn, &[("id", ""), ("name", ""), ("secret", "")]);
        conn.seed_rows(
            "SELECT `id`,`name`,`secret` FROM `db`.`t` LIMIT 1",
            projection_rows(
                &[("id", "INT"), ("name", "VARCHAR"), ("secret", "VARCHAR")],
                vec![vec![
                    Some(b"1".to_vec()),
                    Some(b"alice".to_vec()),
                    Some(b"hidden1".to_vec()),
                ]],
            ),
        );
        conn.seed_rows(
            "SELECT `id`,`name` FROM `db`.`t`",
            projection_rows(
                &[("id", "INT"), ("name", "VARCHAR")],
                vec![
                    vec![Some(b"1".to_vec()), Some(b"alice".to_vec())],
                    vec![Some(b"2".to_vec()), Some(b"bob".to_vec())],
                ],
            ),
        );
        let tctx = tcontext::Background();
        let mut base = newBaseConn(conn.clone(), false, None);
        prepareColumnProjection(&tctx, &mut conf, &mut base).unwrap();
        let meta = dumpTableMeta(
            &tctx,
            &conf,
            &mut base,
            "db",
            &projection_table(TableType::TableTypeBase),
        )
        .unwrap();
        let mut data = SelectAllFromTable(&conf, meta.as_ref(), "", "");
        data.Start(&tctx, &conn).unwrap();
        let mut output = Output(vec![]);
        WriteInsertInCsv(
            &tctx,
            &conf,
            meta.as_ref(),
            data.as_mut(),
            &mut output,
            None,
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(output.0).unwrap(),
            "\"id\",\"name\"\r\n1,\"alice\"\r\n2,\"bob\"\r\n"
        );
    }
}

#[test]
fn dump_publishes_final_nonempty_sql_export_status() {
    let mut conf = default_config_for_test();
    conf.SQL = "SELECT value FROM source".to_owned();
    conf.Consistency = ConsistencyTypeNone.to_owned();
    conf.FileType = FileFormatCSVString.to_owned();
    let mut d = make_dumper(conf);
    d.db.as_ref().unwrap().seed_query(
        "SELECT value FROM source",
        vec!["value".to_owned()],
        vec![vec![Some(b"visible-row".to_vec())]],
    );
    d.db.as_ref().unwrap().seed_query(
        "EXPLAIN SELECT value FROM source",
        vec!["rows".to_owned()],
        vec![vec![Some(b"1".to_vec())]],
    );
    let store = Arc::new(MemStorage::new("task36"));
    d.ext_storage = Some(store.clone());
    d.Dump().unwrap();
    let files = store.files.lock().unwrap();
    assert!(
        files
            .values()
            .any(|bytes| String::from_utf8_lossy(bytes).contains("visible-row"))
    );
    let final_status = d.GetStatus();
    assert_eq!(final_status.FinishedRows, 1.0);
    assert!(final_status.FinishedBytes > 0.0);
    assert_eq!(final_status.ProgressPercent, Some(100.0));
    assert_eq!(final_status.CompletedTables, 1.0);
}

#[test]
fn column_projection_rejects_views_before_schema_queries() {
    let mut conf = projection_config(&[r#"{matcher=["db.t"],columns=["id"]}"#]);
    conf.NoSchemas = false;
    conf.Tables.get_mut("db").unwrap().push(TableInfo {
        Name: "v".into(),
        AvgRowLength: 0,
        Type: TableType::TableTypeView,
    });
    let conn = Conn::new();
    seed_writable_columns(&conn, &[("id", ""), ("secret", "")]);
    conn.seed_rows(
        "SELECT `id`,`secret` FROM `db`.`t` LIMIT 1",
        projection_rows(
            &[("id", "INT"), ("secret", "VARCHAR")],
            vec![vec![Some(b"1".to_vec()), Some(b"hidden".to_vec())]],
        ),
    );
    let mut base = newBaseConn(conn, false, None);
    let err = prepareColumnProjection(&tcontext::Background(), &mut conf, &mut base).unwrap_err();
    assert_eq!(
        err.msg,
        "schema output with an active column filter is not supported when the dump includes views"
    );
}

#[test]
fn column_projection_schema_excludes_removed_columns() {
    let mut conf = projection_config(&[r#"{matcher=["db.t"],columns=["id"]}"#]);
    conf.NoSchemas = false;
    conf.ServerInfo.ServerType = ServerType::ServerTypeMySQL;
    let conn = Conn::new();
    seed_writable_columns(&conn, &[("id", ""), ("secret", "")]);
    conn.seed_rows(
        "SELECT `id`,`secret` FROM `db`.`t` LIMIT 1",
        projection_rows(
            &[("id", "INT"), ("secret", "VARCHAR")],
            vec![vec![Some(b"1".to_vec()), Some(b"hidden".to_vec())]],
        ),
    );
    conn.seed_query(
        "SHOW CREATE TABLE `db`.`t`",
        vec!["Create Table".into()],
        vec![vec![Some(
            b"CREATE TABLE `t` (`id` INT PRIMARY KEY, `secret` VARCHAR(12))".to_vec(),
        )]],
    );
    let mut base = newBaseConn(conn, false, None);
    let ctx = tcontext::Background();
    prepareColumnProjection(&ctx, &mut conf, &mut base).unwrap();
    let meta = dumpTableMeta(
        &ctx,
        &conf,
        &mut base,
        "db",
        &projection_table(TableType::TableTypeBase),
    )
    .unwrap();
    assert!(
        !meta.ShowCreateTable().contains("`secret`"),
        "{}",
        meta.ShowCreateTable()
    );
}

fn seed_schema_projection_table(
    conn: &Conn,
    table: &str,
    columns: &[(&str, &str)],
    create_sql: &str,
) {
    conn.seed_query(
        &format!("SHOW COLUMNS FROM `db`.`{table}`"),
        vec!["Field".into(), "Extra".into()],
        columns
            .iter()
            .map(|(name, _)| vec![Some(name.as_bytes().to_vec()), Some(vec![])])
            .collect(),
    );
    let fields = columns
        .iter()
        .map(|(name, _)| wrapBackTicks(name))
        .collect::<Vec<_>>()
        .join(",");
    conn.seed_rows(
        &format!("SELECT {fields} FROM `db`.`{table}` LIMIT 1"),
        projection_rows(
            columns,
            vec![columns.iter().map(|_| Some(b"1".to_vec())).collect()],
        ),
    );
    conn.seed_query(
        &format!("SHOW CREATE TABLE `db`.`{table}`"),
        vec!["Create Table".into()],
        vec![vec![Some(create_sql.as_bytes().to_vec())]],
    );
}

#[test]
fn column_projection_prepares_ansi_schema_and_caches_filtered_and_plain_tables() {
    let mut conf = projection_config(&[r#"{matcher=["db.t"],columns=["id","name"]}"#]);
    conf.NoSchemas = false;
    conf.ServerInfo.ServerType = ServerType::ServerTypeMySQL;
    conf.SessionParams.insert("sql_mode".into(), "ANSI".into());
    conf.Tables.get_mut("db").unwrap().push(TableInfo {
        Name: "plain".into(),
        AvgRowLength: 0,
        Type: TableType::TableTypeBase,
    });
    let conn = Conn::new();
    seed_schema_projection_table(
        &conn,
        "t",
        &[("id", "INT"), ("name", "VARCHAR"), ("secret", "VARCHAR")],
        r#"CREATE TABLE "t"("id" INT PRIMARY KEY,"name" VARCHAR(12),"secret" VARCHAR(12))"#,
    );
    let plain = r#"CREATE TABLE "plain"("id" INT PRIMARY KEY)"#;
    seed_schema_projection_table(&conn, "plain", &[("id", "INT")], plain);
    let mut base = newBaseConn(conn.clone(), false, None);
    let ctx = tcontext::Background();
    prepareColumnProjection(&ctx, &mut conf, &mut base).unwrap();
    // Changing the network boundary after prepare proves metadata consumes the
    // cached schema rather than issuing a second SHOW CREATE TABLE query.
    for table in ["t", "plain"] {
        conn.seed_query(
            &format!("SHOW CREATE TABLE `db`.`{table}`"),
            vec!["Create Table".into()],
            vec![vec![Some(b"uncached schema must not be consumed".to_vec())]],
        );
    }
    let meta = dumpTableMeta(
        &ctx,
        &conf,
        &mut base,
        "db",
        &projection_table(TableType::TableTypeBase),
    )
    .unwrap();
    assert!(meta.ShowCreateTable().contains("`id`"));
    assert!(meta.ShowCreateTable().contains("`name`"));
    assert!(!meta.ShowCreateTable().contains("`secret`"));
    let plain_table = conf.Tables["db"]
        .iter()
        .find(|table| table.Name == "plain")
        .unwrap();
    assert_eq!(
        dumpTableMeta(&ctx, &conf, &mut base, "db", plain_table)
            .unwrap()
            .ShowCreateTable(),
        plain
    );
}

#[test]
fn column_projection_validates_foreign_keys_after_all_schemas_without_adding_collation() {
    for parent_first in [false, true] {
        for remove_parent in [false, true] {
            let rules = if remove_parent {
                r#"{matcher=["db.parent"],columns=["id"]}"#
            } else {
                r#"{matcher=["db.parent"],columns=["id","name"]}"#
            };
            let mut conf = projection_config(&[rules]);
            conf.NoSchemas = false;
            conf.ServerInfo.ServerType = ServerType::ServerTypeMySQL;
            let child = TableInfo {
                Name: "child".into(),
                AvgRowLength: 0,
                Type: TableType::TableTypeBase,
            };
            let parent = TableInfo {
                Name: "parent".into(),
                AvgRowLength: 0,
                Type: TableType::TableTypeBase,
            };
            conf.Tables.insert(
                "db".into(),
                if parent_first {
                    vec![parent, child]
                } else {
                    vec![child, parent]
                },
            );
            let conn = Conn::new();
            seed_schema_projection_table(
                &conn,
                "child",
                &[("id", "INT"), ("parent_name", "VARCHAR")],
                "CREATE TABLE child(id INT PRIMARY KEY,parent_name VARCHAR(12),FOREIGN KEY(parent_name) REFERENCES parent(name))",
            );
            seed_schema_projection_table(
                &conn,
                "parent",
                &[("id", "INT"), ("name", "VARCHAR"), ("secret", "INT")],
                "CREATE TABLE parent(id INT PRIMARY KEY,name VARCHAR(12),secret INT,KEY(name))",
            );
            let mut base = newBaseConn(conn, false, None);
            let result = prepareColumnProjection(&tcontext::Background(), &mut conf, &mut base);
            if remove_parent {
                assert!(
                    result
                        .unwrap_err()
                        .msg
                        .contains("foreign key references removed column `db`.`parent`.`name`")
                );
            } else {
                result.unwrap();
                let sql = &conf.columnProjection[&("db".into(), "parent".into())].schemaSQL;
                assert!(!sql.contains("CHARACTER SET"), "{sql}");
                assert!(!sql.contains("COLLATE"), "{sql}");
                assert!(!sql.contains("`secret`"), "{sql}");
            }
        }
    }
}

#[test]
fn column_projection_schema_retains_generated_columns_and_indexes_that_depend_on_selected_fields() {
    let mut conf = projection_config(&[r#"{matcher=["db.t"],columns=["id","name"]}"#]);
    conf.NoSchemas = false;
    conf.ServerInfo.ServerType = ServerType::ServerTypeMySQL;
    let conn = Conn::new();
    seed_schema_projection_table(
        &conn,
        "t",
        &[("id", "INT"), ("name", "VARCHAR"), ("secret", "VARCHAR")],
        "CREATE TABLE t(id INT PRIMARY KEY,name VARCHAR(32),secret VARCHAR(32),generated_name VARCHAR(32) GENERATED ALWAYS AS(name) STORED,generated_secret VARCHAR(32) GENERATED ALWAYS AS(secret) STORED,KEY idx_generated_name(generated_name),KEY idx_secret(secret))",
    );
    let mut base = newBaseConn(conn, false, None);
    let ctx = tcontext::Background();
    prepareColumnProjection(&ctx, &mut conf, &mut base).unwrap();
    let meta = dumpTableMeta(
        &ctx,
        &conf,
        &mut base,
        "db",
        &projection_table(TableType::TableTypeBase),
    )
    .unwrap();
    let sql = meta.ShowCreateTable();
    for kept in ["`id`", "`name`", "`generated_name`", "`idx_generated_name`"] {
        assert!(sql.contains(kept), "{sql}");
    }
    for removed in ["`secret`", "`generated_secret`", "`idx_secret`"] {
        assert!(!sql.contains(removed), "{sql}");
    }
    assert_eq!(meta.ColumnNames(), vec!["id", "name"]);
    let ast = crate::schema_projection::parse_table_schema(&mut schema_parser::New(), sql).unwrap();
    assert_eq!(ast.create_table.Cols.len(), 3);
}

#[test]
fn column_projection_unchanged_writable_columns_and_no_schemas_skip_schema_analysis() {
    for (columns, no_schemas) in [("*", false), ("id", true)] {
        let mut conf =
            projection_config(&[&format!(r#"{{matcher=["db.t"],columns=["{columns}"]}}"#)]);
        conf.NoSchemas = no_schemas;
        conf.ServerInfo.ServerType = ServerType::ServerTypeMySQL;
        conf.SessionParams
            .insert("sql_mode".into(), "INVALID_MODE".into());
        let original = "CREATE TABLE t(id INT,secret INT,generated_value INT GENERATED ALWAYS AS(id+1) VIRTUAL,PRIMARY KEY(id,secret)) PARTITION BY KEY() PARTITIONS 2";
        let conn = Conn::new();
        seed_schema_projection_table(&conn, "t", &[("id", "INT"), ("secret", "INT")], original);
        let mut base = newBaseConn(conn, false, None);
        let ctx = tcontext::Background();
        prepareColumnProjection(&ctx, &mut conf, &mut base).unwrap();
        let meta = dumpTableMeta(
            &ctx,
            &conf,
            &mut base,
            "db",
            &projection_table(TableType::TableTypeBase),
        )
        .unwrap();
        assert_eq!(
            meta.ShowCreateTable(),
            if no_schemas { "" } else { original }
        );
    }
}

#[test]
fn column_projection_invisible_columns_require_explicit_fields() {
    let mut conf = projection_config(&[]);
    let conn = Conn::new();
    seed_writable_columns(&conn, &[("id", ""), ("inv", "invisible")]);
    conn.seed_rows(
        "SELECT `id`,`inv` FROM `db`.`t` LIMIT 1",
        projection_rows(
            &[("id", "INT"), ("inv", "INT")],
            vec![vec![Some(b"1".to_vec()), Some(b"2".to_vec())]],
        ),
    );
    let mut base = newBaseConn(conn, false, None);
    prepareColumnProjection(&tcontext::Background(), &mut conf, &mut base).unwrap();
    assert_eq!(
        conf.columnProjection[&("db".into(), "t".into())].selectField,
        "`id`,`inv`"
    );
}

#[test]
fn column_projection_generated_columns_modes_and_invisible_attributes() {
    for (stored, columns, names, expected) in [
        (
            false,
            vec![
                ("id", ""),
                ("stored", "STORED GENERATED"),
                ("virtual", "VIRTUAL GENERATED"),
                ("invisible", "STORED GENERATED INVISIBLE"),
            ],
            vec!["id"],
            "`id`",
        ),
        (
            true,
            vec![
                ("id", ""),
                ("stored", "stored generated"),
                ("virtual", "virtual generated"),
                ("invisible", "stored generated invisible"),
            ],
            vec!["id", "stored", "invisible"],
            "`id`,`stored`,`invisible`",
        ),
        (
            true,
            vec![("id", ""), ("stored", "STORED GENERATED")],
            vec!["id", "stored"],
            "*",
        ),
        (
            false,
            vec![("id", ""), ("inv", "INVISIBLE")],
            vec!["id", "inv"],
            "`id`,`inv`",
        ),
        (
            true,
            vec![("id", ""), ("inv", "STORED GENERATED INVISIBLE")],
            vec!["id", "inv"],
            "`id`,`inv`",
        ),
    ] {
        let mut conf = projection_config(&[]);
        if stored {
            conf.IncludeGeneratedColumns = GeneratedColumnsStored.into();
        }
        let conn = Conn::new();
        seed_writable_columns(&conn, &columns);
        let fields =
            columnNamesToSelectFields(&names.iter().map(|n| n.to_string()).collect::<Vec<_>>())
                .join(",");
        let types = names.iter().map(|n| (*n, "INT")).collect::<Vec<_>>();
        conn.seed_rows(
            &format!("SELECT {fields} FROM `db`.`t` LIMIT 1"),
            projection_rows(
                &types,
                vec![names.iter().map(|_| Some(b"1".to_vec())).collect()],
            ),
        );
        let mut base = newBaseConn(conn, false, None);
        prepareColumnProjection(&tcontext::Background(), &mut conf, &mut base).unwrap();
        let projection = &conf.columnProjection[&("db".into(), "t".into())];
        assert_eq!(projection.selectField, expected);
        assert_eq!(
            projection
                .sourceTypes
                .iter()
                .map(|c| c.Name())
                .collect::<Vec<_>>(),
            names
        );
        assert_eq!(
            projection
                .selectedTypes
                .iter()
                .map(|c| c.Name())
                .collect::<Vec<_>>(),
            names
        );
    }
}

#[test]
fn generated_columns_csv_data_changes_while_schema_is_unchanged() {
    let schema =
        "CREATE TABLE t(id INT PRIMARY KEY,a INT,s INT AS(a*2) STORED,v INT AS(a+1) VIRTUAL)";
    let mut schemas = Vec::new();
    for (mode, where_filter, expected) in [
        (
            GeneratedColumnsNone,
            false,
            "\"id\",\"a\"\r\n1,10\r\n2,20\r\n",
        ),
        ("", true, "\"id\",\"a\"\r\n2,20\r\n"),
        (GeneratedColumnsNone, true, "\"id\",\"a\"\r\n2,20\r\n"),
        (
            GeneratedColumnsStored,
            false,
            "\"id\",\"a\",\"s\"\r\n1,10,20\r\n2,20,40\r\n",
        ),
    ] {
        let mut conf = projection_config(&[]);
        conf.NoSchemas = false;
        conf.FileType = FileFormatCSVString.into();
        if !mode.is_empty() {
            conf.IncludeGeneratedColumns = mode.into();
        }
        if where_filter {
            conf.Where = "a > 10".into();
        }
        validateIncludeGeneratedColumns(&mut conf).unwrap();
        conf.ServerInfo.ServerType = ServerType::ServerTypeMySQL;
        let conn = Conn::new();
        seed_writable_columns(
            &conn,
            &[
                ("id", ""),
                ("a", ""),
                ("s", "STORED GENERATED"),
                ("v", "VIRTUAL GENERATED"),
            ],
        );
        let names = if mode == GeneratedColumnsStored {
            vec!["id", "a", "s"]
        } else {
            vec!["id", "a"]
        };
        let types = names.iter().map(|n| (*n, "INT")).collect::<Vec<_>>();
        let mut data: Vec<Vec<Option<Vec<u8>>>> = [vec!["1", "10", "20"], vec!["2", "20", "40"]]
            .iter()
            .map(|r| {
                r[..names.len()]
                    .iter()
                    .map(|v| Some(v.as_bytes().to_vec()))
                    .collect()
            })
            .collect::<Vec<_>>();
        let fields =
            columnNamesToSelectFields(&names.iter().map(|n| n.to_string()).collect::<Vec<_>>())
                .join(",");
        conn.seed_rows(
            &format!("SELECT {fields} FROM `db`.`t` LIMIT 1"),
            projection_rows(&types, vec![data[0].clone()]),
        );
        conn.seed_query(
            "SHOW CREATE TABLE `db`.`t`",
            vec!["Create Table".into()],
            vec![vec![Some(schema.as_bytes().to_vec())]],
        );
        let ctx = tcontext::Background();
        let mut base = newBaseConn(conn.clone(), false, None);
        prepareColumnProjection(&ctx, &mut conf, &mut base).unwrap();
        let meta = dumpTableMeta(
            &ctx,
            &conf,
            &mut base,
            "db",
            &projection_table(TableType::TableTypeBase),
        )
        .unwrap();
        assert_eq!(meta.ShowCreateTable(), schema);
        let where_clause = if where_filter { " WHERE a > 10 " } else { "" };
        let query = format!(
            "SELECT {} FROM `db`.`t`{where_clause}",
            meta.SelectedField()
        );
        if where_filter {
            data.remove(0);
        }
        conn.seed_rows(&query, projection_rows(&types, data));
        let mut ir = SelectAllFromTable(&conf, meta.as_ref(), "", "");
        let storage = Arc::new(MemStorage::new("generated-columns-csv"));
        let mut writer = NewWriter(ctx, 0, Arc::new(conf), conn, storage.clone(), None);
        writer
            .WriteTableData(meta.as_ref(), ir.as_mut(), 0)
            .unwrap();
        assert_eq!(
            String::from_utf8(storage.ReadFile("db.t.000000000.csv").unwrap()).unwrap(),
            expected
        );
        writer
            .WriteTableMeta("db", "t", meta.ShowCreateTable())
            .unwrap();
        schemas.push(storage.ReadFile("db.t-schema.sql").unwrap());
    }
    assert!(schemas.iter().all(|schema| schema == &schemas[0]));
}

#[test]
fn lock_retry_filters_dump_tables() {
    // Arm the existing SQL mock after discovery, immediately before LOCK TABLES.
    // The filter accepts every table; only the database boundary returns 1146.
    struct DropAfterDiscovery {
        db: DB,
        armed: std::sync::atomic::AtomicBool,
    }
    impl Filter for DropAfterDiscovery {
        fn MatchSchema(&self, _: &str) -> bool {
            true
        }
        fn MatchTable(&self, _: &str, table: &str) -> bool {
            if table == "missing" && !self.armed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                self.db
                    .fail_queue
                    .lock()
                    .unwrap()
                    .push_back(Error::with_mysql(MySQLError {
                        Number: ErrNoSuchTable,
                        Message: "Table 'db.missing' doesn't exist".into(),
                    }));
            }
            true
        }
    }

    for retain_table in [true, false] {
        let mut conf = default_config_for_test();
        conf.Consistency = ConsistencyTypeLock.into();
        conf.ServerInfo.ServerType = ServerType::ServerTypeMySQL;
        conf.NoData = true;
        let db = DB::new();
        conf.TableFilter = Arc::new(DropAfterDiscovery {
            db: db.clone(),
            armed: std::sync::atomic::AtomicBool::new(false),
        });
        db.seed_query(
            "SHOW DATABASES",
            vec!["Database".into()],
            vec![vec![Some(b"db".to_vec())]],
        );
        let mut tables = vec![vec![
            Some(b"missing".to_vec()),
            Some(b"BASE TABLE".to_vec()),
            Some(b"1".to_vec()),
        ]];
        if retain_table {
            tables.push(vec![
                Some(b"kept".to_vec()),
                Some(b"BASE TABLE".to_vec()),
                Some(b"1".to_vec()),
            ]);
        }
        db.seed_query(
            "SELECT TABLE_NAME,TABLE_TYPE,AVG_ROW_LENGTH FROM INFORMATION_SCHEMA.TABLES WHERE TABLE_SCHEMA='db'",
            vec!["TABLE_NAME".into(), "TABLE_TYPE".into(), "AVG_ROW_LENGTH".into()],
            tables,
        );
        db.seed_query(
            "SHOW CREATE DATABASE `db`",
            vec!["Create Database".into()],
            vec![vec![Some(b"CREATE DATABASE db".to_vec())]],
        );
        // Seed both schemas so the old path reaches the output assertion.
        for table in ["kept", "missing"] {
            db.seed_query(
                &format!("SHOW COLUMNS FROM `db`.`{table}`"),
                vec!["FIELD".into(), "EXTRA".into()],
                vec![],
            );
            db.seed_query(
                &format!("SHOW CREATE TABLE `db`.`{table}`"),
                vec!["Create Table".into()],
                vec![vec![Some(
                    format!("CREATE TABLE {table}(id INT)").into_bytes(),
                )]],
            );
        }
        let storage = Arc::new(MemStorage::new("lock-retry"));
        let mut dumper = make_dumper(conf);
        dumper.db = Some(db.clone());
        dumper.ext_storage = Some(storage.clone());
        dumper.Dump().unwrap();
        assert!(
            db.fail_queue.lock().unwrap().is_empty(),
            "1146 must be consumed"
        );
        assert!(
            storage.ReadFile("db.missing-schema.sql").is_err(),
            "1146-filtered table must not be exported"
        );
        if retain_table {
            assert!(
                storage.ReadFile("db.kept-schema.sql").is_ok(),
                "remaining table must still be exported"
            );
        }
        assert_eq!(
            dumper.totalTables.load(std::sync::atomic::Ordering::SeqCst),
            i64::from(retain_table)
        );
        dumper.Close().unwrap();
    }
}

#[test]
fn TestSQLWriterReadinessOrdering() {
    let mut conf = default_config_for_test();
    conf.SQL = "SELECT 7".into();
    conf.FileType = FileFormatCSVString.into();
    conf.Consistency = ConsistencyTypeFlush.into();
    conf.ServerInfo.ServerType = ServerType::ServerTypeMySQL;
    conf.PosAfterConnect = true;
    conf.Threads = 2;
    let mut dumper = make_dumper(conf);
    let store = Arc::new(MemStorage::new("memory"));
    dumper.ext_storage = Some(store.clone());
    let db = dumper.db.as_ref().unwrap().clone();
    for position in ["100", "200"] {
        db.seed_query(
            "SHOW MASTER STATUS",
            vec![
                "File".into(),
                "Position".into(),
                "Binlog_Do_DB".into(),
                "Binlog_Ignore_DB".into(),
            ],
            vec![vec![
                Some(b"mysql-bin.000001".to_vec()),
                Some(position.as_bytes().to_vec()),
                Some(vec![]),
                Some(vec![]),
            ]],
        );
    }
    db.seed_query(
        "EXPLAIN SELECT 7",
        vec!["rows".into()],
        vec![vec![Some(b"1".to_vec())]],
    );
    db.seed_query(
        "SELECT 7",
        vec!["value".into()],
        vec![vec![Some(b"7".to_vec())]],
    );
    dumper.Dump().unwrap();
    let activity = db.activity.lock().unwrap();
    let unlock = activity
        .iter()
        .position(|(_, sql)| sql == "UNLOCK TABLES")
        .unwrap();
    let transactions = activity[..unlock]
        .iter()
        .filter(|(_, sql)| sql.starts_with("START TRANSACTION"))
        .map(|(id, _)| *id)
        .collect::<Vec<_>>();
    assert_eq!(transactions, [2, 3, 4]);
    let snapshot_reads = activity
        .iter()
        .enumerate()
        .filter(|(_, (_, sql))| sql == "SHOW MASTER STATUS")
        .map(|(position, _)| position)
        .collect::<Vec<_>>();
    assert!(snapshot_reads[0] < unlock && unlock < snapshot_reads[1]);
    let finish = String::from_utf8(store.ReadFile(metadataFileName).unwrap()).unwrap();
    assert!(
        finish.contains("Pos: 100") && finish.contains("Pos: 200"),
        "{finish}"
    );
    assert!(
        finish.contains("AFTER CONNECTION POOL ESTABLISHED"),
        "{finish}"
    );
    assert_eq!(dumper.metrics.completedChunks.load(Ordering::SeqCst), 1);
    assert_eq!(dumper.GetStatus().FinishedRows, 1.0);
    assert_eq!(dumper.GetStatus().ProgressPercent, Some(100.0));
}
