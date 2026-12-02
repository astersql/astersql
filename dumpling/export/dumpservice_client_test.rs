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

use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

static SOCKET_ID: AtomicU64 = AtomicU64::new(0);

pub(crate) struct TestService {
    pub address: String,
    socket: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl TestService {
    pub fn new<F>(respond: F) -> Self
    where
        F: Fn(http::Request<RecvStream>, h2::server::SendResponse<Bytes>) + Send + Sync + 'static,
    {
        let id = SOCKET_ID.fetch_add(1, Ordering::Relaxed);
        let socket = std::env::temp_dir().join(format!("dump-{}-{id}.sock", std::process::id()));
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (stop, stopped) = oneshot::channel();
        let thread = thread::spawn(move || {
            let runtime = Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let listener = tokio::net::UnixListener::from_std(listener).unwrap();
                let respond = Arc::new(respond);
                tokio::pin!(stopped);
                loop {
                    tokio::select! {
                        _ = &mut stopped => break,
                        item = listener.accept() => {
                            let (socket, _) = item.unwrap();
                            let respond = respond.clone();
                            tokio::spawn(async move {
                                let mut connection = h2::server::handshake(socket).await.unwrap();
                                while let Some(Ok((request, response))) = connection.accept().await {
                                    respond(request, response);
                                }
                            });
                        }
                    }
                }
            });
        });
        Self {
            address: format!("unix://{}", socket.display()),
            socket,
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

impl Drop for TestService {
    fn drop(&mut self) {
        drop(self.stop.take());
        self.thread.take().unwrap().join().unwrap();
        std::fs::remove_file(&self.socket).unwrap();
    }
}

pub(crate) fn response(
    mut respond: h2::server::SendResponse<Bytes>,
    code: u16,
    data: impl Into<Bytes>,
    trailers: Option<HeaderMap>,
) {
    let mut stream = respond
        .send_response(
            http::Response::builder().status(code).body(()).unwrap(),
            false,
        )
        .unwrap();
    stream.send_data(data.into(), trailers.is_none()).unwrap();
    if let Some(trailers) = trailers {
        stream.send_trailers(trailers).unwrap();
    }
}

fn range() -> Range {
    Range {
        start: vec![0, 0xff],
        end: vec![0x10],
    }
}

#[test]
fn TestDumpServiceURL() {
    for address in [
        "",
        "/tmp/dumper.sock",
        "unix://",
        "unix:///",
        "unix:relative.sock",
        "unix:/tmp/dumper.sock",
        "unix://localhost/tmp/dumper.sock",
        "unix://user@localhost/tmp/dumper.sock",
        "http://localhost/dumper.sock",
        "tcp://localhost:1234",
        "unix:///tmp/dumper.sock?",
        "unix:///tmp/dumper.sock?x=1",
        "unix:///tmp/dumper.sock#",
        "unix:///tmp/dumper.sock#fragment",
        "unix:///tmp/%00.sock",
        "unix:///tmp/%zz.sock",
    ] {
        assert!(parse_socket_url(address).is_err(), "{address}");
        assert!(Client::new(address).is_err(), "{address}");
    }
    for (address, path) in [
        ("unix:///tmp/dumper.sock", "/tmp/dumper.sock"),
        (
            "unix:///tmp/dump%20service%23.sock",
            "/tmp/dump service#.sock",
        ),
    ] {
        assert_eq!(parse_socket_url(address).unwrap(), Path::new(path));
        drop(Client::new(address).unwrap());
    }
}

#[test]
fn TestDumpServiceClientErrors() {
    let context = tcontext::Background();
    let client =
        Client::connect_to("/tmp/dumpling-test-nonexistent-parent/missing.sock".into()).unwrap();
    assert!(
        client
            .shards(&context, &range())
            .unwrap_err()
            .msg
            .contains("request dump service shards")
    );
    assert!(
        client
            .scan(&context, &range())
            .err()
            .unwrap()
            .msg
            .contains("request dump service scan")
    );
    let (context, cancel) = context.WithCancel();
    cancel.call();
    assert!(
        client
            .shards(&context, &range())
            .unwrap_err()
            .msg
            .contains("context canceled")
    );
    assert!(
        client
            .scan(&context, &range())
            .err()
            .unwrap()
            .msg
            .contains("context canceled")
    );

    let service = TestService::new(|_, respond| response(respond, 503, " not ready\n", None));
    let client = Client::new(&service.address).unwrap();
    let context = tcontext::Background();
    assert!(
        client
            .scan(&context, &range())
            .err()
            .unwrap()
            .msg
            .ends_with("503 Service Unavailable: not ready")
    );
    assert!(
        client
            .shards(&context, &range())
            .unwrap_err()
            .msg
            .ends_with("503 Service Unavailable: not ready")
    );
}

#[test]
fn TestKVProtocolRows() {
    let mut key = Vec::with_capacity(8);
    let mut value = Vec::with_capacity(8);
    assert!(
        read_kv_row(
            &mut &[2, 0, 0, 0, 2, 0, 0, 0, b'k', 0, b'v', 0xff][..],
            &mut key,
            &mut value
        )
        .unwrap()
    );
    assert_eq!(key, [b'k', 0]);
    assert_eq!(value, [b'v', 0xff]);
    assert!(!read_kv_row(&mut &[][..], &mut key, &mut value).unwrap());
    for (frame, error) in [
        (
            &[0, 0, 0, 0, 0, 0, 0, 0][..],
            "invalid kv row with empty key",
        ),
        (&[2, 0][..], "read kv row key size: unexpected EOF"),
        (
            &[2, 0, 0, 0, 0][..],
            "read kv row value size: unexpected EOF",
        ),
        (
            &[2, 0, 0, 0, 0, 0, 0, 0, b'k'][..],
            "read kv row key: unexpected EOF",
        ),
        (
            &[1, 0, 0, 0, 2, 0, 0, 0, b'k', b'v'][..],
            "read kv row value: unexpected EOF",
        ),
    ] {
        assert_eq!(
            read_kv_row(&mut &frame[..], &mut key, &mut value)
                .unwrap_err()
                .msg,
            error
        );
    }

    let service = TestService::new(|request, respond| {
        assert_eq!(request.method(), http::Method::GET);
        assert_eq!(
            request.uri().query(),
            Some("end_key_hex=10&start_key_hex=00ff")
        );
        assert!(!request.headers().contains_key("content-type"));
        match request.uri().path() {
            "/data" => {
                let mut trailers = HeaderMap::new();
                trailers.insert(STATUS_TRAILER, "complete".parse().unwrap());
                response(
                    respond,
                    200,
                    Bytes::from_static(&[1, 0, 0, 0, 1, 0, 0, 0, b'k', b'v']),
                    Some(trailers),
                );
            }
            "/shards" => response(
                respond,
                200,
                r#"{"ranges":[{"start_key_hex":"00ff","end_key_hex":"01"},{"start_key_hex":"01","end_key_hex":"10"}]}"#,
                None,
            ),
            other => panic!("unexpected path {other}"),
        }
    });
    let client = Client::new(&service.address).unwrap();
    let context = tcontext::Background();
    let mut scan = client.scan(&context, &range()).unwrap();
    assert!(scan.read_row(&mut key, &mut value).unwrap());
    assert_eq!(key, [b'k']);
    assert_eq!(value, [b'v']);
    assert!(!scan.read_row(&mut key, &mut value).unwrap());
    scan.close();
    assert_eq!(
        client.shards(&context, &range()).unwrap(),
        [
            Range {
                start: vec![0, 255],
                end: vec![1]
            },
            Range {
                start: vec![1],
                end: vec![16]
            },
        ]
    );

    for encoded in [
        "[]",
        r#"[{"start_key_hex":"zz","end_key_hex":"10"}]"#,
        r#"[{"start_key_hex":"00ff","end_key_hex":"00ff"}]"#,
        r#"[{"start_key_hex":"01","end_key_hex":"10"}]"#,
        r#"[{"start_key_hex":"00ff","end_key_hex":"02"},{"start_key_hex":"01","end_key_hex":"10"}]"#,
        r#"[{"start_key_hex":"00ff","end_key_hex":"11"}]"#,
        r#"[{"start_key_hex":"00ff","end_key_hex":"01"}]"#,
    ] {
        assert!(
            decode_shards(&range(), serde_json::from_str(encoded).unwrap()).is_err(),
            "{encoded}"
        );
    }

    for (status, detail, expected) in [
        (
            None,
            "",
            "dump service scan ended without a completion trailer",
        ),
        (
            Some("failed"),
            "missing%20kv+file",
            "dump service scan failed: missing kv file",
        ),
        (
            Some("failed"),
            "%zz",
            "decode dump service scan error: invalid URL escape",
        ),
        (
            Some("unknown"),
            "",
            "dump service scan ended with unknown status \"unknown\"",
        ),
    ] {
        let service = TestService::new(move |_, respond| {
            let trailers = status.map(|status| {
                let mut headers = HeaderMap::new();
                headers.insert(STATUS_TRAILER, status.parse().unwrap());
                headers.insert(ERROR_TRAILER, detail.parse().unwrap());
                headers
            });
            response(respond, 200, "", trailers)
        });
        let client = Client::new(&service.address).unwrap();
        let mut scan = client.scan(&context, &range()).unwrap();
        assert_eq!(
            scan.read_row(&mut key, &mut value).unwrap_err().msg,
            expected
        );
        scan.close();
    }
}
