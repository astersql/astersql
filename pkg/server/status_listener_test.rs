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
