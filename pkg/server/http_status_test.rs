// Copyright 2026 AsterSQL.
// Copyright 2017 PingCAP, Inc.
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

// Status HTTP 监听器的端到端测试。
//
// 通过临时端口启动完整测试服务器，并直接发送 HTTP 请求，验证健康状态、
// Prometheus 指标响应以及服务器关闭时两个监听器的生命周期。

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use crate::http_status::{Ballast, Method, Request, serve_error};
use crate::server::{Domain, Server, ServerConfig, ServerDriver, StatusConfig};
use astersql_planner_extstore::{Context, NewExtStorage, SetGlobalExtStorageForTest};

/// 为测试服务器提供稳定名称的最小驱动实现。
struct Driver;
impl ServerDriver for Driver {
    fn name(&self) -> &str {
        "status-test"
    }
}

/// 提供 status 响应所需固定元数据的测试 Domain。
struct TestDomain;
impl Domain for TestDomain {
    fn server_id(&self) -> u64 {
        11
    }

    fn start_timestamp(&self) -> i64 {
        1
    }

    fn global_system_variables(&self) -> BTreeMap<String, String> {
        BTreeMap::from([
            ("init_connect".into(), "set @secret = 1".into()),
            (
                "tidb_cloud_storage_uri".into(),
                "s3://bucket/path?access-key=key&region=us-east-1".into(),
            ),
        ])
    }
}

#[test]
fn test_starthttp_server_commit_f0a0a80() {
    use astersql_store_driver::{StoreCacheStatus, TiKVDriver};

    let server = Server::new_test(ServerConfig::default(), Arc::new(Driver));
    let router = crate::http_status::build_status_router(server.clone());

    for (path, allowed, disallowed) in [
        ("/regions/cache/status", Method::Get, Method::Post),
        ("/regions/cache/refresh", Method::Post, Method::Get),
    ] {
        let mut request = Request {
            method: disallowed,
            path: path.into(),
            query: HashMap::new(),
            raw_query: "store_id=7".into(),
            headers: HashMap::new(),
            body: vec![],
        };
        assert_eq!(router.handle(&request).status, 405, "{path}");
        request.method = allowed;
        let response = router.handle(&request);
        assert_eq!(response.status, 501, "{path}");
        assert_eq!(
            response.body,
            b"store does not support region cache refresh\n"
        );
        request.raw_query.clear();
        let response = router.handle(&request);
        assert_eq!(response.status, 400, "{path}");
        assert_eq!(response.body, b"store_id is required\n");
    }

    let backend = Arc::new(TestRegionCacheBackend::default());
    let mut driver = TiKVDriver::with_backend(backend.clone());
    let store = driver
        .Open("tikv://pd:2379?keyspaceName=region-cache")
        .unwrap();
    let request = |method, path: &str, query: &str| Request {
        method,
        path: path.into(),
        query: HashMap::new(),
        raw_query: query.into(),
        headers: HashMap::new(),
        body: vec![],
    };
    let status = router.handle(&request(Method::Get, "/regions/cache/status", "store_id=7"));
    assert_eq!(status.status, 200);
    assert_eq!(status.headers["Content-Type"], "application/json");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&status.body).unwrap(),
        serde_json::json!({"ready": false, "failed": 0, "remaining": 2})
    );
    let refresh = request(
        Method::Post,
        "/regions/cache/refresh",
        "store_id=7&reset=1&detail=1",
    );
    let response = router
        .handle_with_disconnect(&refresh, &mut || true)
        .expect("the closed peer must not suppress refresh dispatch");
    assert_eq!(response.status, 200);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&response.body).unwrap(),
        serde_json::json!({
            "ready": false, "failed": 0, "remaining": 2, "in_progress": true,
            "stores": [{"keyspace": "region-cache", "cluster_id": store.GetClusterID(),
                        "ready": false, "failed": 0, "remaining": 2, "in_progress": true}]
        })
    );
    assert_eq!(
        *backend.cache.calls.lock().unwrap(),
        [("status", 7), ("reset", 7), ("start", 7)]
    );
    *backend.cache.status.lock().unwrap() = StoreCacheStatus {
        ready: true,
        ..Default::default()
    };
    let status = router.handle(&request(Method::Get, "/regions/cache/status", "store_id=7"));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&status.body).unwrap(),
        serde_json::json!({"ready": true, "failed": 0, "remaining": 0})
    );
    store.Close().unwrap();
    server.close();
}

#[derive(Debug, Default)]
struct TestRegionCacheBackend {
    inner: astersql_store_driver::InMemoryBackend,
    cache: Arc<TestRegionCache>,
}

#[derive(Debug)]
struct TestRegionCache {
    status: std::sync::Mutex<astersql_store_driver::StoreCacheStatus>,
    calls: std::sync::Mutex<Vec<(&'static str, u64)>>,
}

impl Default for TestRegionCache {
    fn default() -> Self {
        Self {
            status: std::sync::Mutex::new(astersql_store_driver::StoreCacheStatus {
                matched: 2,
                ..Default::default()
            }),
            calls: std::sync::Mutex::default(),
        }
    }
}

impl astersql_store_driver::StoreCacheRefresh for TestRegionCache {
    fn cache_status(
        &self,
        store_id: u64,
    ) -> Result<astersql_store_driver::StoreCacheStatus, String> {
        self.calls.lock().unwrap().push(("status", store_id));
        Ok(*self.status.lock().unwrap())
    }

    fn start_cache_refresh(
        &self,
        store_id: u64,
    ) -> Result<astersql_store_driver::StoreCacheStatus, String> {
        self.calls.lock().unwrap().push(("start", store_id));
        let mut status = self.status.lock().unwrap();
        status.in_progress = true;
        Ok(*status)
    }

    fn reset_cache_refresh(&self, store_id: u64) -> Result<(), String> {
        self.calls.lock().unwrap().push(("reset", store_id));
        self.status.lock().unwrap().failed = 0;
        Ok(())
    }
}

impl astersql_store_driver::DriverBackend for TestRegionCacheBackend {
    fn open_pd(
        &self,
        addrs: &[String],
        keyspace: &str,
        security: &astersql_store_driver::Security,
        options: &astersql_store_driver::PdClientOptions,
    ) -> Result<u64, astersql_store_driver::DriverError> {
        self.inner.open_pd(addrs, keyspace, security, options)
    }

    fn new_safe_point_kv(
        &self,
        cluster_id: u64,
        keyspace: &str,
        tls: Option<&astersql_store_driver::TlsConfig>,
    ) -> Result<astersql_store_driver::SafePointKvSetup, astersql_store_driver::DriverError> {
        self.inner.new_safe_point_kv(cluster_id, keyspace, tls)
    }

    fn current_timestamp(&self, scope: &str) -> Result<u64, astersql_store_driver::DriverError> {
        self.inner.current_timestamp(scope)
    }

    fn region_cache_refresh(&self) -> Option<Arc<dyn astersql_store_driver::StoreCacheRefresh>> {
        Some(self.cache.clone())
    }
}

#[test]
fn nextgen_global_variables_route_masks_diagnostic_secrets() {
    astersql_sessionctx_variable::register_builtin_sysvars();
    let server = Server::new_test(ServerConfig::default(), Arc::new(Driver));
    server.run(Arc::new(TestDomain)).unwrap();
    let router = crate::http_status::build_status_router(server.clone());
    let request = Request {
        method: Method::Get,
        path: "/variables/global".into(),
        query: HashMap::new(),
        raw_query: String::new(),
        headers: HashMap::new(),
        body: vec![],
    };
    let response = router.handle(&request);
    if astersql_config_kerneltype::IsNextGen() {
        assert_eq!(response.status, 200);
        assert_eq!(response.headers["Cache-Control"], "no-store");
        let values: BTreeMap<String, String> = serde_json::from_slice(&response.body).unwrap();
        assert_eq!(values["init_connect"], "******");
        assert_eq!(
            values["tidb_cloud_storage_uri"],
            "s3://bucket/path?access-key=xxxxxx&region=us-east-1"
        );
    } else {
        assert_eq!(response.status, 404);
    }
    server.close();
}

fn ballast_request(method: Method, body: &[u8]) -> Request {
    Request {
        method,
        path: "/debug/ballast-object-sz".into(),
        query: HashMap::new(),
        raw_query: String::new(),
        headers: HashMap::new(),
        body: body.to_vec(),
    }
}

#[test]
fn ballast_handler_matches_go_method_body_and_error_contract() {
    let ballast = Arc::new(Ballast::new(16));

    let response = ballast.handler(&ballast_request(Method::Post, b"8"));
    assert_eq!(response.status, 200);
    assert!(response.body.is_empty());
    assert_eq!(ballast.size(), 8);

    let response = ballast.handler(&ballast_request(Method::Post, b" 4 "));
    assert_eq!(response.status, 400);
    assert_eq!(ballast.size(), 8);

    let response = ballast.handler(&ballast_request(Method::Post, b"-1"));
    assert_eq!(response.status, 400);
    assert!(response.headers.is_empty());
    assert_eq!(
        String::from_utf8(response.body).expect("UTF-8 error response"),
        "newSz cannot be negative: -1"
    );

    let response = ballast.handler(&ballast_request(Method::Post, b"17"));
    assert_eq!(response.status, 400);
    assert_eq!(
        String::from_utf8(response.body).expect("UTF-8 error response"),
        "newSz cannot be bigger than 16 but it has value 17"
    );

    let response = ballast.handler(&ballast_request(Method::Put, b""));
    assert_eq!(response.status, 200);
    assert!(response.body.is_empty());
}

#[test]
fn serve_error_matches_go_headers_and_line_terminated_body() {
    let response = serve_error(500, "broken");
    assert_eq!(response.status, 500);
    assert_eq!(
        response.headers["Content-Type"],
        "text/plain; charset=utf-8"
    );
    assert_eq!(response.headers["X-Go-Pprof"], "1");
    assert_eq!(response.body, b"broken\n");
}

#[test]
/// 验证 `/status` 可用，并且关闭服务器会同步停止 status 与 MySQL 监听器。
fn status_listener_reports_health_and_exits_during_shutdown() {
    let server = Server::new_test(
        ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            status: StatusConfig {
                report_status: true,
                host: "127.0.0.1".into(),
                port: 0,
                ..StatusConfig::default()
            },
            ..ServerConfig::default()
        },
        Arc::new(Driver),
    );
    server
        .run(Arc::new(TestDomain))
        .expect("start status listener");
    let status_addr = server
        .status_listener_addr()
        .expect("status listener address");
    let mysql_addr = server.listener_addr().expect("MySQL listener address");

    let mut stream = TcpStream::connect(status_addr).expect("connect status listener");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set status timeout");
    stream
        .write_all(b"GET /status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .expect("write status request");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("read status response");
    assert!(response.starts_with("HTTP/1.1 200 OK"));
    assert!(response.contains("\"connections\":0"));

    server.close();
    assert!(!server.health());
    assert!(TcpStream::connect(status_addr).is_err());
    assert!(TcpStream::connect(mysql_addr).is_err());
}

#[test]
fn schema_route_uses_tikv_domain_runtime() {
    let (domain, _) =
        astersql_session::runtime::CreateAnalyzeSession().expect("initialize canonical domain");
    domain
        .ddl_create_database("schema_route_test", false)
        .expect("create schema");
    domain
        .ddl_create_table(
            "schema_route_test",
            astersql_meta_model::TableInfo {
                Name: astersql_parser_ast::NewCIStr("schema_route_table"),
                ..Default::default()
            },
            false,
        )
        .expect("create table");
    let server = Server::new_test(
        ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            status: StatusConfig {
                report_status: true,
                host: "127.0.0.1".into(),
                port: 0,
                ..StatusConfig::default()
            },
            ..ServerConfig::default()
        },
        Arc::new(Driver),
    );
    server
        .run(Arc::new(crate::runtime::CanonicalServerDomain::new(domain)))
        .expect("start canonical status listener");
    let address = server.status_listener_addr().expect("status address");
    let mut stream = TcpStream::connect(address).expect("connect status listener");
    stream
        .write_all(b"GET /schema HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .expect("write schema request");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("read schema response");
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert!(response.contains("schema_route_test"), "{response}");
    assert!(response.contains("schema_route_table"), "{response}");

    let mut stream = TcpStream::connect(address).expect("connect status listener");
    stream
        .write_all(b"GET /schema/schema_route_test HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .expect("write database schema request");
    let mut database_response = String::new();
    stream
        .read_to_string(&mut database_response)
        .expect("read database schema response");
    assert!(
        database_response.starts_with("HTTP/1.1 200 OK"),
        "{database_response}"
    );
    assert!(
        database_response.contains("schema_route_table"),
        "{database_response}"
    );
    server.close();
}

#[test]
fn tiflash_report_updates_canonical_domain_replica() {
    let (domain, _) =
        astersql_session::runtime::CreateAnalyzeSession().expect("initialize canonical domain");
    domain
        .ddl_create_database("replica_report_test", false)
        .expect("create schema");
    let table = domain
        .ddl_create_table(
            "replica_report_test",
            astersql_meta_model::TableInfo {
                Name: astersql_parser_ast::NewCIStr("t"),
                ..Default::default()
            },
            false,
        )
        .expect("create table");
    domain
        .ddl_set_tiflash_replica("replica_report_test", "t", 1, Vec::new())
        .expect("configure replica");
    let server = Server::new_test(
        ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            status: StatusConfig {
                report_status: true,
                host: "127.0.0.1".into(),
                port: 0,
                ..StatusConfig::default()
            },
            ..ServerConfig::default()
        },
        Arc::new(Driver),
    );
    server
        .run(Arc::new(crate::runtime::CanonicalServerDomain::new(
            Arc::clone(&domain),
        )))
        .expect("start canonical status listener");
    let address = server.status_listener_addr().expect("status address");
    for (flash_regions, available) in [(1, false), (2, true), (1, false)] {
        let body = format!(
            "{{\"id\":{},\"region_count\":2,\"flash_region_count\":{flash_regions}}}",
            table.ID
        );
        let mut stream = TcpStream::connect(address).expect("connect status listener");
        stream
            .write_all(
                format!(
                    "POST /tiflash/replica-deprecated HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .expect("write TiFlash report");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("read TiFlash response");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert_eq!(
            domain
                .table_by_name("replica_report_test", "t")
                .expect("table")
                .TiFlashReplica
                .as_ref()
                .expect("replica")
                .Available,
            available
        );
    }
    server.close();
}

#[test]
fn tiflash_replica_summary_reports_live_tables_gate_and_query_validation() {
    let (domain, _) =
        astersql_session::runtime::CreateAnalyzeSession().expect("initialize canonical domain");
    domain
        .ddl_create_database("replica_summary_test", false)
        .expect("create schema");
    domain
        .ddl_create_table(
            "replica_summary_test",
            astersql_meta_model::TableInfo {
                Name: astersql_parser_ast::NewCIStr("t"),
                ..Default::default()
            },
            false,
        )
        .expect("create table");
    let server = Server::new_test(
        ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            status: StatusConfig {
                report_status: true,
                host: "127.0.0.1".into(),
                port: 0,
                ..StatusConfig::default()
            },
            ..ServerConfig::default()
        },
        Arc::new(Driver),
    );
    server
        .run(Arc::new(crate::runtime::CanonicalServerDomain::new(
            Arc::clone(&domain),
        )))
        .expect("start canonical status listener");
    let address = server.status_listener_addr().expect("status address");
    let request = |line: &str| {
        let mut stream = TcpStream::connect(address).expect("connect status listener");
        stream
            .write_all(format!("{line}\r\nHost: localhost\r\nConnection: close\r\n\r\n").as_bytes())
            .expect("write status request");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("read status response");
        response
    };

    let empty = request("GET /tiflash/replica HTTP/1.1");
    assert!(empty.starts_with("HTTP/1.1 200 OK"), "{empty}");
    assert!(empty.contains("\"table_count\":0"), "{empty}");
    assert!(empty.contains("\"can_disable\":true"), "{empty}");

    domain
        .ddl_set_tiflash_replica("replica_summary_test", "t", 1, Vec::new())
        .expect("configure replica");
    domain.set_global_system_variable(
        astersql_sessionctx_vardef::TiDBColumnarStorageEnabled,
        "OFF",
    );
    let live = request("GET /tiflash/replica?reload=true HTTP/1.1");
    assert!(live.starts_with("HTTP/1.1 200 OK"), "{live}");
    assert!(live.contains("\"table_count\":1"), "{live}");
    assert!(live.contains("\"can_disable\":false"), "{live}");
    assert!(live.contains("\"reloaded\":true"), "{live}");
    assert!(
        live.contains("\"tidb_columnar_storage_enabled\":\"OFF\""),
        "{live}"
    );

    let invalid = request("GET /tiflash/replica?reload=maybe HTTP/1.1");
    assert!(invalid.starts_with("HTTP/1.1 400 Bad Request"), "{invalid}");
    let post = request("POST /tiflash/replica HTTP/1.1");
    assert!(
        post.starts_with("HTTP/1.1 405 Method Not Allowed"),
        "{post}"
    );
    server.close();
}

#[test]
/// 验证 `/metrics` 返回 Prometheus 文本格式的成功响应。
fn status_listener_exposes_prometheus_metrics() {
    let server = Server::new_test(
        ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            status: StatusConfig {
                report_status: true,
                host: "127.0.0.1".into(),
                port: 0,
                ..StatusConfig::default()
            },
            ..ServerConfig::default()
        },
        Arc::new(Driver),
    );
    server
        .run(Arc::new(TestDomain))
        .expect("start status listener");
    let status_addr = server
        .status_listener_addr()
        .expect("status listener address");

    let mut stream = TcpStream::connect(status_addr).expect("connect status listener");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set metrics timeout");
    stream
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .expect("write metrics request");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("read metrics response");

    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert!(
        response.contains("Content-Type: text/plain; version=0.0.4"),
        "{response}"
    );
    server.close();
}

#[test]
fn status_listener_downloads_plan_replayer_from_ext_storage() {
    let root = std::env::temp_dir().join(format!(
        "astersql-plan-replayer-status-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).expect("create storage root");
    let context = Context::background();
    let storage = NewExtStorage(&context, &format!("file://{}", root.display()), "")
        .expect("create local ext storage");
    storage
        .WriteFile(&context, "replayer/replayer_test.zip", b"zip-body")
        .expect("write plan replayer fixture");
    SetGlobalExtStorageForTest(Some(Arc::clone(&storage)));

    let server = Server::new_test(
        ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            status: StatusConfig {
                report_status: true,
                host: "127.0.0.1".into(),
                port: 0,
                ..StatusConfig::default()
            },
            ..ServerConfig::default()
        },
        Arc::new(Driver),
    );
    server.run(Arc::new(TestDomain)).expect("start server");
    let status_addr = server.status_listener_addr().expect("status address");

    let mut stream = TcpStream::connect(status_addr).expect("connect status listener");
    stream
        .write_all(
            b"GET /plan_replayer/dump/replayer_test.zip HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .expect("write download request");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).expect("read response");
    let separator = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP header separator");
    let headers = String::from_utf8_lossy(&response[..separator]);
    assert!(headers.starts_with("HTTP/1.1 200 OK"), "{headers}");
    assert!(
        headers.contains("Content-Type: application/zip"),
        "{headers}"
    );
    assert!(
        headers.contains("filename=\"plan_replayer.zip\""),
        "{headers}"
    );
    assert_eq!(&response[separator + 4..], b"zip-body");

    server.close();
    SetGlobalExtStorageForTest(None);
    storage.Close();
    std::fs::remove_dir_all(&root).expect("remove storage root");
}

#[test]
fn maintenance_routes_reject_user_keyspace_before_runtime_access() {
    struct UserDomain;
    impl Domain for UserDomain {
        fn server_id(&self) -> u64 {
            1
        }
        fn start_timestamp(&self) -> i64 {
            0
        }
        fn dxf_history_available(&self) -> bool {
            false
        }
    }
    let server = Server::new_test(
        ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            status: StatusConfig {
                report_status: true,
                host: "127.0.0.1".into(),
                port: 0,
                ..Default::default()
            },
            ..Default::default()
        },
        Arc::new(Driver),
    );
    server.run(Arc::new(UserDomain)).unwrap();
    let router = crate::http_status::build_status_router(server.clone());
    for path in [
        "/dxf/schedule/task_cleanup_batch_size",
        "/dxf/schedule/max_concurrent_task",
    ] {
        for method in [Method::Get, Method::Post] {
            let request = Request {
                method,
                path: path.into(),
                query: HashMap::new(),
                raw_query: String::new(),
                headers: HashMap::new(),
                body: vec![],
            };
            assert_eq!(router.handle(&request).status, 404);
        }
    }
    server.close();
}

#[test]
fn profiling_routes_log_request_fields_over_tcp() {
    use astersql_util_logutil::log::{LogField, background_logger};
    let server = Server::new_test(
        ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            status: StatusConfig {
                report_status: true,
                host: "127.0.0.1".into(),
                port: 0,
                ..StatusConfig::default()
            },
            ..ServerConfig::default()
        },
        Arc::new(Driver),
    );
    server.run(Arc::new(TestDomain)).unwrap();
    let logger = background_logger();
    for route in [
        "/debug/pprof/",
        "/debug/pprof/heap?debug=1&gc=1",
        "/debug/pprof/goroutine?debug=2",
        "/debug/pprof/allocs?debug=1",
        "/debug/pprof/block?debug=1",
        "/debug/pprof/threadcreate?debug=1",
        "/debug/pprof/cmdline",
        "/debug/pprof/profile?seconds=5",
        "/debug/pprof/mutex?debug=1",
        "/debug/pprof/symbol",
        "/debug/pprof/trace",
        "/debug/zip?seconds=1",
        "/debug/gogc",
        "/debug/ballast-object-sz",
    ] {
        let mut stream = TcpStream::connect(server.status_listener_addr().unwrap()).unwrap();
        let remote = stream.local_addr().unwrap().to_string();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        write!(stream, "GET {route} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(
            response.starts_with("HTTP/1.1 200 OK"),
            "{route}: {response}"
        );
        let entries: Vec<_> = logger
            .entries()
            .into_iter()
            .filter(|entry| {
                entry.message == "profiling request received"
                    && entry
                        .fields
                        .contains(&LogField::String("remote-addr".into(), remote.clone()))
            })
            .collect();
        let profiling = route.starts_with("/debug/pprof/") || route.starts_with("/debug/zip");
        assert_eq!(entries.len(), usize::from(profiling), "{route}");
        if profiling {
            let (path, query) = route.split_once('?').unwrap_or((route, ""));
            let fields = &entries[0].fields;
            assert!(fields.contains(&LogField::String("method".into(), "GET".into())));
            assert!(fields.contains(&LogField::String("path".into(), path.into())));
            for pair in query.split('&').filter(|pair| !pair.is_empty()) {
                let (key, value) = pair.split_once('=').unwrap();
                assert!(fields.contains(&LogField::String(key.into(), value.into())));
            }
        }
    }
    server.close();
}

#[test]
fn profiling_log_query_values_match_go_first_value_and_decode_rules() {
    use astersql_util_logutil::log::{LogField, background_logger};
    let server = Server::new_test(ServerConfig::default(), Arc::new(Driver));
    let router = crate::http_status::build_status_router(server);
    let logger = background_logger();
    for (raw, expected) in [
        (
            "seconds=%35&seconds=9&debug=2&gc=1&ignored=secret",
            vec![("seconds", "5"), ("debug", "2"), ("gc", "1")],
        ),
        ("seconds=&seconds=9&debug&gc=", vec![]),
        ("seconds=%ZZ&debug=1&gc=2;bad=1", vec![("debug", "1")]),
        (
            "%73econds=5&debug=a+b&gc=%2B",
            vec![("seconds", "5"), ("debug", "a b"), ("gc", "+")],
        ),
    ] {
        let before = logger.entries().len();
        let mut request = ballast_request(Method::Get, b"");
        request.path = "/debug/pprof/log-query-contract".into();
        request.raw_query = raw.into();
        assert_eq!(router.handle(&request).status, 200);
        let entries = logger.entries();
        let entries: Vec<_> = entries[before..]
            .iter()
            .filter(|entry| {
                entry
                    .fields
                    .contains(&LogField::String("path".into(), request.path.clone()))
            })
            .collect();
        assert_eq!(entries.len(), 1);
        let fields = &entries[0].fields;
        for key in ["seconds", "debug", "gc"] {
            let actual: Vec<_> = fields.iter().filter(|field| field.key() == key).collect();
            let wanted = expected.iter().find(|(name, _)| *name == key);
            assert_eq!(
                actual,
                wanted
                    .map(|(_, value)| LogField::String(key.into(), (*value).into()))
                    .as_ref()
                    .into_iter()
                    .collect::<Vec<_>>()
            );
        }
        assert!(!fields.iter().any(|field| field.key() == "ignored"));
    }
    // The wrapper must log even when the downstream handler rejects a method.
    let before = logger.entries().len();
    let mut request = ballast_request(Method::Post, b"");
    request.path = "/debug/zip".into();
    assert_eq!(router.handle(&request).status, 405);
    assert!(logger.entries()[before..].iter().any(|entry| {
        entry.message == "profiling request received"
            && entry
                .fields
                .contains(&LogField::String("method".into(), "POST".into()))
    }));
}

#[test]
fn advertised_status_info_returns_the_local_ddl_identity() {
    struct IdentityDomain;
    impl Domain for IdentityDomain {
        fn server_id(&self) -> u64 {
            11
        }
        fn start_timestamp(&self) -> i64 {
            1
        }
        fn local_ddl_id(&self) -> String {
            "local-ddl-id".into()
        }
    }
    let server = Server::new_test(
        ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            status: StatusConfig {
                host: "127.0.0.1".into(),
                port: 0,
                ..StatusConfig::default()
            },
            ..ServerConfig::default()
        },
        Arc::new(Driver),
    );
    server.run(Arc::new(IdentityDomain)).unwrap();
    let mut stream = TcpStream::connect(server.status_listener_addr().unwrap()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream
        .write_all(b"GET /info HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    server.close();
    let body: serde_json::Value =
        serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body["ddl_id"], "local-ddl-id");
    assert_ne!(body["ddl_id"], "11", "server_id is not the DDL identity");
}

#[test]
fn advertised_status_start_requests_configured_host_and_close_cancels_inflight_request() {
    struct IdentityDomain;
    impl Domain for IdentityDomain {
        fn server_id(&self) -> u64 {
            11
        }
        fn start_timestamp(&self) -> i64 {
            1
        }
        fn local_ddl_id(&self) -> String {
            "local-ddl-id".into()
        }
    }
    for complete in [true, false] {
        // The advertised host is distinct from the listening host, at the
        // same effective port. Only the external network peer is substituted.
        let endpoint = std::net::TcpListener::bind("[::1]:0").unwrap();
        let port = endpoint.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        let (closed_tx, closed_rx) = std::sync::mpsc::channel();
        let peer = std::thread::spawn(move || {
            let (mut stream, _) = endpoint.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            tx.send(String::from_utf8(request).unwrap()).unwrap();
            if complete {
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 25\r\n\r\n{\"ddl_id\":\"local-ddl-id\"}").unwrap();
            }
            match stream.read(&mut byte) {
                Ok(0) => {}
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
                result => panic!("shutdown did not cancel diagnostics: {result:?}"),
            }
            closed_tx.send(()).unwrap();
        });
        let server = Server::new_test(
            ServerConfig {
                host: "127.0.0.1".into(),
                port: 0,
                advertise_address: "::1".into(),
                status: StatusConfig {
                    host: "127.0.0.1".into(),
                    port,
                    ..StatusConfig::default()
                },
                ..ServerConfig::default()
            },
            Arc::new(Driver),
        );
        server.run(Arc::new(IdentityDomain)).unwrap();
        let request = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(request.starts_with("GET /info HTTP/1.1\r\n"));
        assert!(
            request
                .to_lowercase()
                .contains(&format!("host: [::1]:{port}\r\n"))
        );
        if complete {
            closed_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        let closing = std::time::Instant::now();
        server.close();
        peer.join().unwrap();
        assert!(closing.elapsed() < Duration::from_secs(2));
    }
}

#[test]
fn advertised_status_disabled_does_not_read_domain_identity() {
    struct NoIdentityDomain;
    impl Domain for NoIdentityDomain {
        fn server_id(&self) -> u64 {
            11
        }
        fn start_timestamp(&self) -> i64 {
            1
        }
        fn local_ddl_id(&self) -> String {
            panic!("disabled status must not read DDL identity")
        }
    }
    let server = Server::new_test(
        ServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            advertise_address: "unused.invalid".into(),
            status: StatusConfig {
                report_status: false,
                ..StatusConfig::default()
            },
            ..ServerConfig::default()
        },
        Arc::new(Driver),
    );
    server.run(Arc::new(NoIdentityDomain)).unwrap();
    server.close();
}

#[test]
fn test_starthttp_server_commit_30455d4() {
    use crate::http_status::{active_jobs_body, build_diagnostic_router, build_status_router};
    use astersql_server_handler_tikvhandler::keyspace_jobs::{MAX_BYTES, PATH};
    struct System;
    impl Domain for System {
        fn server_id(&self) -> u64 {
            1
        }
        fn start_timestamp(&self) -> i64 {
            0
        }
        fn active_jobs_available(&self) -> bool {
            true
        }
    }
    let server = Server::new_test(ServerConfig::default(), Arc::new(Driver));
    server.set_domain(Arc::new(System));
    let mut req = Request {
        method: Method::Post,
        path: PATH.into(),
        query: Default::default(),
        raw_query: String::new(),
        headers: Default::default(),
        body: br#"{"keyspaces":["ks"]}"#.to_vec(),
    };
    assert_eq!(
        build_diagnostic_router(server.clone()).handle(&req).status,
        404
    );
    let router = build_status_router(server);
    let response = router.handle(&req);
    if astersql_config_kerneltype::IsNextGen() {
        assert_eq!(response.status, 200);
        assert_eq!(response.headers["Cache-Control"], "no-store");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&response.body).unwrap(),
            serde_json::json!({"keyspaces":[{"keyspace":"ks","error":"keyspace runtime unavailable"}]})
        );
        req.method = Method::Get;
        assert_eq!(router.handle(&req).status, 405);
    } else {
        assert_eq!(response.status, 404);
    }
    let bytes = vec![b' '; MAX_BYTES + 9];
    let mut reader = bytes.as_slice();
    let body = active_jobs_body(&mut reader, &format!("Content-Length: {}", bytes.len())).unwrap();
    assert_eq!(body.len(), MAX_BYTES + 1);
    assert_eq!(reader.len(), 8);
    let fragments = (&bytes[..17]).chain(&bytes[17..MAX_BYTES]);
    assert_eq!(
        active_jobs_body(fragments, &format!("Content-Length: {MAX_BYTES}"))
            .unwrap()
            .len(),
        MAX_BYTES
    );
    assert_eq!(
        active_jobs_body(
            &b"1\r\n{\r\n1\r\n}\r\n0\r\n\r\n"[..],
            "Transfer-Encoding: chunked"
        )
        .unwrap(),
        b"{}"
    );
}
