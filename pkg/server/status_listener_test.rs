// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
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

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::server::{Domain, Server, ServerConfig, ServerDriver, StatusConfig};
use crate::status_listener::{StatusAcceptor, StatusListener};

struct Driver;

impl ServerDriver for Driver {
    fn name(&self) -> &str {
        "status-listener-test"
    }
}

struct TestDomain;

impl Domain for TestDomain {
    fn server_id(&self) -> u64 {
        1
    }

    fn start_timestamp(&self) -> i64 {
        1
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "astersql-status-listener-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create status listener TLS directory");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn is_timeout(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

#[test]
#[allow(non_snake_case)]
fn TestStatusServerHTTPMethods() {
    use crate::http_status::{Method, Response, Router, serve_status_loop};

    // Supply our own mux on the normal status serving loop.
    let mut config = status_config();
    config.status.report_status = false;
    let server = Server::new_test(config, Arc::new(Driver));
    server.run(Arc::new(TestDomain)).unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    let listener = StatusListener::new(socket).unwrap();
    let address = listener.local_addr();
    server.set_status_listener(listener.clone());
    let mut grpc = grpcio::ServerBuilder::new(Arc::new(grpcio::Environment::new(1)))
        .build()
        .unwrap();
    grpc.start();
    *server.status_grpc.lock().unwrap() = Some(grpc);
    let router = Router::default();
    router.add(
        "/",
        Arc::new(|request| {
            let method = match &request.method {
                Method::Get => "GET",
                Method::Post => "POST",
                Method::Put => "PUT",
                Method::Delete => "DELETE",
                Method::Other(name) => name.as_str(),
            };
            Response {
                status: 204,
                headers: [("X-Request-Method".into(), method.into())].into(),
                body: Vec::new(),
            }
        }),
    );
    let worker = server.clone();
    server.set_status_worker(std::thread::spawn(move || {
        serve_status_loop(worker, listener, router, None);
    }));

    // Classify each method on its own connection, including a fragmented PATCH.
    let responses = std::panic::catch_unwind(|| {
        for method in [
            "GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH",
        ] {
            let mut stream = TcpStream::connect_timeout(&address, WAIT).unwrap();
            stream.set_read_timeout(Some(WAIT)).unwrap();
            stream.set_write_timeout(Some(WAIT)).unwrap();
            let request =
                format!("{method} / HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
            if method == "PATCH" {
                stream.set_nodelay(true).unwrap();
                stream.write_all(&request.as_bytes()[..2]).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_millis(100)))
                    .unwrap();
                assert!(
                    matches!(stream.peek(&mut [0]), Err(error) if is_timeout(&error)),
                    "status server responded to an incomplete PATCH method"
                );
                stream.set_read_timeout(Some(WAIT)).unwrap();
                stream.write_all(&request.as_bytes()[2..]).unwrap();
            } else {
                stream.write_all(request.as_bytes()).unwrap();
            }
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            assert!(
                response.starts_with("HTTP/1.1 204 "),
                "{method}: {response}"
            );
            assert!(
                response.contains(&format!("\r\nX-Request-Method: {method}\r\n")),
                "{response}"
            );
        }
    });
    close_async(&server)
        .recv_timeout(WAIT)
        .expect("status serving did not finish");
    if let Err(error) = responses {
        std::panic::resume_unwind(error);
    }
}

#[test]
#[allow(non_snake_case)]
fn TestStatusServerClose() {
    for (name, tls, prefix) in [
        ("silent-tcp", false, b"".as_slice()),
        ("partial-http", false, b"GET".as_slice()),
        ("silent-tls", true, b"".as_slice()),
    ] {
        let temp = TempDir::new(name);
        let certificate = temp.0.join("server-cert.pem");
        let key = temp.0.join("server-key.pem");
        if tls {
            astersql_util::misc::CreateCertificates(
                &certificate,
                &key,
                2048,
                astersql_util::misc::PublicKeyAlgorithm::Rsa,
                astersql_util::misc::SignatureAlgorithm::Unspecified,
            )
            .expect("create status TLS certificate");
        }
        let server = Server::new_test(
            ServerConfig {
                host: "127.0.0.1".into(),
                port: 0,
                status: StatusConfig {
                    report_status: true,
                    host: "127.0.0.1".into(),
                    port: 0,
                    tls_certificate: tls.then(|| certificate.to_string_lossy().into_owned()),
                    tls_key: tls.then(|| key.to_string_lossy().into_owned()),
                    ..StatusConfig::default()
                },
                ..ServerConfig::default()
            },
            Arc::new(Driver),
        );
        server
            .run(Arc::new(TestDomain))
            .expect("start status server");
        let address = server
            .status_listener_addr()
            .expect("status listener address");
        let mut connection = TcpStream::connect(address).expect("connect status listener");
        connection
            .set_read_timeout(Some(Duration::from_millis(500)))
            .expect("set status read timeout");
        let deadline = Instant::now() + Duration::from_secs(5);
        while server.status_connection_count() == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            server.status_connection_count(),
            1,
            "{name}: status worker did not accept the connection"
        );
        if !prefix.is_empty() {
            connection
                .write_all(prefix)
                .expect("write partial status prefix");
        }
        server.close();

        let mut byte = [0_u8; 1];
        loop {
            match connection.read(&mut byte) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(error) => {
                    assert!(
                        !is_timeout(&error),
                        "{name}: shutdown left the status connection open"
                    );
                    break;
                }
            }
        }
    }
}

struct DelayedStatusAcceptor {
    listener: Mutex<Option<TcpListener>>,
    connection: Mutex<Option<(TcpStream, SocketAddr)>>,
    entered: Mutex<Option<mpsc::Sender<()>>>,
    release: (Mutex<bool>, Condvar),
}

impl StatusAcceptor for DelayedStatusAcceptor {
    fn accept(&self) -> std::io::Result<(TcpStream, SocketAddr)> {
        if let Some(entered) = self.entered.lock().expect("entered lock poisoned").take() {
            entered.send(()).expect("signal delayed accept");
        }
        let (released, wake) = &self.release;
        let mut released = released.lock().expect("release lock poisoned");
        while !*released {
            released = wake.wait(released).expect("release lock poisoned");
        }
        self.connection
            .lock()
            .expect("connection lock poisoned")
            .take()
            .ok_or_else(|| std::io::Error::other("delayed connection already consumed"))
    }

    fn close(&self) -> std::io::Result<()> {
        self.listener.lock().expect("listener lock poisoned").take();
        Ok(())
    }
}

#[test]
#[allow(non_snake_case)]
fn TestStatusListenerCloseDuringAccept() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind delayed status listener");
    let address = listener.local_addr().expect("delayed listener address");
    let mut client = TcpStream::connect(address).expect("connect delayed status listener");
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set delayed client read timeout");
    let connection = listener.accept().expect("accept delayed status connection");
    let (entered_tx, entered_rx) = mpsc::channel();
    let acceptor = Arc::new(DelayedStatusAcceptor {
        listener: Mutex::new(Some(listener)),
        connection: Mutex::new(Some(connection)),
        entered: Mutex::new(Some(entered_tx)),
        release: (Mutex::new(false), Condvar::new()),
    });
    let status_listener = StatusListener::new_for_test(acceptor.clone(), address);
    let accepting_listener = status_listener.clone();
    let (accepted_tx, accepted_rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result = accepting_listener.accept();
        accepted_tx
            .send(result.map(|_| ()))
            .expect("report delayed accept result");
    });

    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("wait until accept is blocked");
    status_listener.close().expect("close status listener");
    {
        let (released, wake) = &acceptor.release;
        *released.lock().expect("release lock poisoned") = true;
        wake.notify_all();
    }

    let error = accepted_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("wait for delayed accept")
        .expect_err("accept must reject a connection returned after close");
    assert_eq!(error.kind(), std::io::ErrorKind::NotConnected);
    worker.join().expect("join delayed accept worker");

    let mut byte = [0_u8; 1];
    assert_eq!(client.read(&mut byte).expect("read closed connection"), 0);
    status_listener
        .close()
        .expect("close status listener twice");
}

#[path = "../owner/etcdhelper/test_server.rs"]
mod test_server;

use crate::server::AutoIdBackend;
use crate::standby::{StandbyController, StandbyReadyServer, StandbyShutdownServer};

const WAIT: Duration = Duration::from_secs(5);

struct StatusStore(Vec<String>);

impl astersql_meta_autoid::IdStore for StatusStore {
    fn run_in_transaction(
        &self,
        _: &mut dyn FnMut(
            &mut dyn astersql_meta_autoid::IdTransaction,
        ) -> astersql_meta_autoid::Result<()>,
    ) -> astersql_meta_autoid::Result<()> {
        panic!("campaigning must not allocate IDs")
    }
}

impl astersql_autoid_service::AutoIdStorage for StatusStore {
    fn uuid(&self) -> &str {
        "status-test"
    }
    fn keyspace_id(&self) -> u32 {
        u32::MAX
    }
    fn etcd_namespace(&self) -> String {
        String::new()
    }
}

impl Domain for StatusStore {
    fn server_id(&self) -> u64 {
        1
    }
    fn start_timestamp(&self) -> i64 {
        1
    }
    fn auto_id_backend(&self) -> Option<AutoIdBackend> {
        Some(AutoIdBackend {
            endpoints: self.0.clone(),
            options: etcd_client::ConnectOptions::new(),
            store: Arc::new(StatusStore(self.0.clone())),
        })
    }
}

fn status_config() -> ServerConfig {
    ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        status: StatusConfig {
            port: 0,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn close_async(server: &Arc<Server>) -> mpsc::Receiver<()> {
    let server = server.clone();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        server.close();
        let _ = tx.send(());
    });
    rx
}

fn assert_closed(server: &Server) {
    assert!(server.status_listener_addr().is_none());
    assert!(server.status_grpc.lock().unwrap().is_none());
    assert!(!server.is_auto_id_owner());
    assert!(server.status_init.is_cancelled());
}

fn eventually(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !condition() {
        assert!(Instant::now() < deadline, "status lifecycle deadline");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
#[allow(non_snake_case)]
fn TestStatusServerClose_startup_errors() {
    let server = Server::new_test(status_config(), Arc::new(Driver));
    let address = "127.0.0.1:1234".parse().unwrap();
    server.set_domain(Arc::new(StatusStore(Vec::new())));
    assert!(server.setup_auto_id_service(address).unwrap().is_none());
    server.set_domain(Arc::new(StatusStore(vec!["http://[invalid".into()])));
    assert!(
        server
            .setup_auto_id_service(address)
            .err()
            .unwrap()
            .starts_with("initialize auto ID service failed")
    );
    assert!(server.status_grpc.lock().unwrap().is_none());
    server.close();
    assert!(server.setup_auto_id_service(address).unwrap().is_none());
    assert!(!server.initialize_status(address).unwrap());
    assert!(server.start_status_http().is_err());
    assert_closed(&server);
}

#[test]
#[allow(non_snake_case)]
fn TestStatusServerClose_blocked_lease() {
    let _guard = crate::diagnostic_http_test::DIAGNOSTIC_MODE_TEST_LOCK
        .lock()
        .unwrap();
    // Accept the etcd HTTP/2 connection but never answer the grant.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = Server::new_test(status_config(), Arc::new(Driver));
    server.set_domain(Arc::new(StatusStore(vec![
        listener.local_addr().unwrap().to_string(),
    ])));
    server.start_status_http().unwrap();
    let mut accepted = None;
    eventually(|| {
        accepted = listener.accept().ok();
        accepted.is_some()
    });
    let (mut stream, _) = accepted.unwrap();
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let mut preface = [0; 24];
    stream.read_exact(&mut preface).unwrap();
    assert_eq!(&preface, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
    // Send HTTP/2 SETTINGS and wait for the first gRPC DATA frame. This
    // excludes cancellation during connect, before the LeaseGrant request.
    stream.write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0]).unwrap();
    loop {
        let mut header = [0; 9];
        stream.read_exact(&mut header).unwrap();
        let len = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
        let mut payload = vec![0; len];
        stream.read_exact(&mut payload).unwrap();
        if header[3] == 0 && len > 5 {
            assert_eq!(&payload[5..], &[8, 10]); // LeaseGrantRequest TTL = 10
            break;
        }
    }
    close_async(&server).recv_timeout(WAIT).unwrap();
    assert_closed(&server);
    let mut bytes = [0; 4096];
    loop {
        match stream.read(&mut bytes) {
            Ok(0) => break,
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => break,
            Err(error) => panic!("lease connection still active: {error}"),
        }
    }
}

#[test]
#[allow(non_snake_case)]
fn TestStatusServerClose_blocked_campaign() {
    let _guard = crate::diagnostic_http_test::DIAGNOSTIC_MODE_TEST_LOCK
        .lock()
        .unwrap();
    let etcd = test_server::TestEtcd::start();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let endpoints = vec![etcd.endpoint.clone()];
    let mut client = runtime
        .block_on(etcd_client::Client::connect(&endpoints, None))
        .unwrap();
    let store = Arc::new(StatusStore(endpoints));
    let owner = runtime
        .block_on(astersql_autoid_service::Service::new_with_client(
            "existing",
            client.clone(),
            store.clone(),
        ))
        .unwrap();
    eventually(|| owner.is_owner());
    let original = runtime.block_on(client.leases()).unwrap().leases()[0].id();
    for initializing in [true, false] {
        let server = Server::new_test(status_config(), Arc::new(Driver));
        server.set_domain(store.clone());
        let (entered, waiting) = mpsc::channel();
        if initializing {
            let token = server.status_init.clone();
            *server.before_status_publish.lock().unwrap() = Some(Box::new(move || {
                entered.send(()).unwrap();
                eventually(|| token.is_cancelled());
            }));
        }
        server.start_status_http().unwrap();
        if initializing {
            waiting.recv_timeout(WAIT).unwrap();
        } else {
            eventually(|| server.status_grpc.lock().unwrap().is_some());
        }
        eventually(|| {
            runtime
                .block_on(client.get(
                    astersql_autoid_service::AUTO_ID_LEADER_PATH,
                    Some(etcd_client::GetOptions::new().with_prefix()),
                ))
                .unwrap()
                .kvs()
                .len()
                == 2
        });
        close_async(&server).recv_timeout(WAIT).unwrap();
        assert_closed(&server);
        let leases = runtime.block_on(client.leases()).unwrap();
        assert_eq!(leases.leases().len(), 1);
        assert_eq!(leases.leases()[0].id(), original);
        assert!(owner.is_owner());
    }
    runtime.block_on(owner.close());

    #[cfg(unix)]
    {
        // Verify that the published service actually receives RPCs on the
        // status listener. A mismatched keyspace must be rejected before KV.
        let server = Server::new_test(status_config(), Arc::new(Driver));
        server.run(store).unwrap();
        eventually(|| server.is_auto_id_owner());
        let address = server.status_listener_addr().unwrap();
        let channel = grpcio::ChannelBuilder::new(Arc::new(grpcio::Environment::new(1)))
            .connect(&address.to_string());
        let rpc = kvproto::autoid::AutoIdAllocClient::new(channel);
        let request = kvproto::autoid::AutoIdRequest {
            keyspace: Some(kvproto::autoid::AutoIDRequest_oneof_keyspace::KeyspaceId(1)),
            ..Default::default()
        };
        let err = rpc
            .alloc_auto_id_opt(&request, grpcio::CallOption::default().timeout(WAIT))
            .unwrap_err();
        assert!(err.to_string().contains("not leader"), "{err}");
        close_async(&server).recv_timeout(WAIT).unwrap();
        assert_closed(&server);
        assert!(
            runtime
                .block_on(client.leases())
                .unwrap()
                .leases()
                .is_empty()
        );
    }
}

struct Drain {
    entering: mpsc::Sender<()>,
    resume: Mutex<mpsc::Receiver<()>>,
    draining: mpsc::Sender<()>,
    drained: Mutex<mpsc::Receiver<()>>,
}

impl StandbyController for Drain {
    fn wait_for_activate(&self) {}
    fn end_standby(&self, _: Result<(), String>) {}
    fn handler(
        &self,
        _: Arc<dyn StandbyShutdownServer>,
    ) -> Option<(String, crate::http_status::Router)> {
        self.entering.send(()).unwrap();
        self.resume.lock().unwrap().recv_timeout(WAIT).unwrap();
        None
    }
    fn on_connection_active(&self) {}
    fn prepare_for_activation(&self, _: &dyn StandbyReadyServer) -> Result<(), String> {
        Ok(())
    }
    fn on_server_created(&self, _: &dyn StandbyReadyServer) {}
    fn on_server_shutdown(&self, server: &dyn StandbyShutdownServer) {
        server.auto_id_service_close();
        self.draining.send(()).unwrap();
        self.drained.lock().unwrap().recv_timeout(WAIT).unwrap();
    }
}

#[test]
#[allow(non_snake_case)]
fn TestStatusServerClose_async_init_and_starter_drain() {
    let _guard = crate::diagnostic_http_test::DIAGNOSTIC_MODE_TEST_LOCK
        .lock()
        .unwrap();
    let (entering, entered) = mpsc::channel();
    let (resume, paused) = mpsc::channel();
    let (draining, drain_started) = mpsc::channel();
    let (finish, drained) = mpsc::channel();
    let server = Server::with_standby(
        status_config(),
        Arc::new(Driver),
        Arc::new(Drain {
            entering,
            resume: Mutex::new(paused),
            draining,
            drained: Mutex::new(drained),
        }),
    )
    .unwrap();
    server.set_domain(Arc::new(StatusStore(vec!["http://[invalid".into()])));
    server.start_status_http().unwrap();
    entered.recv_timeout(WAIT).unwrap();
    let closed = close_async(&server);
    drain_started.recv_timeout(WAIT).unwrap();
    assert!(
        !server
            .initialize_status("127.0.0.1:1".parse().unwrap())
            .unwrap()
    );
    assert!(server.start_status_http().is_err());
    finish.send(()).unwrap();
    assert!(matches!(
        closed.recv_timeout(Duration::from_millis(50)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    assert!(server.is_shutdown());
    resume.send(()).unwrap();
    closed.recv_timeout(WAIT).unwrap();
    assert_closed(&server);
}
