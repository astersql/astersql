// Copyright 2026 AsterSQL.
// Copyright 2018 PingCAP, Inc.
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

// 命名空间包装行为测试。
//
// 用内存 KV 代替真实 etcd，验证 `SetEtcdCliByNamespace` 后写入落在带前缀的 key 上。

use etcd_client::proto::{
    PbCompactionRequest, PbCompactionResponse, PbDeleteRequest, PbDeleteResponse, PbEvent,
    PbKeyValue, PbKvServer, PbKvService, PbPutRequest, PbPutResponse, PbRangeRequest,
    PbRangeResponse, PbResponseHeader, PbTxnRequest, PbTxnResponse, PbWatchRequest,
    PbWatchRequestUnion, PbWatchResponse, PbWatchServer, PbWatchService,
};
use etcd_client::{Client, WatchOptions};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio_stream::wrappers::TcpListenerStream;
use tokio_stream::{Stream, StreamExt};
use tonic::transport::Server;
use tonic::{Request, Response, Status};
use util_etcd::{NamespacedClient, SetEtcdCliByNamespace};

#[derive(Clone, Default)]
/// 线程安全的内存 KV，模拟 etcd 存储。
struct SharedKv {
    entries: Arc<Mutex<HashMap<String, String>>>,
}

impl SharedKv {
    fn put(&self, key: String, value: String) {
        self.entries.lock().unwrap().insert(key, value);
    }

    fn get(&self, key: &str) -> Option<String> {
        self.entries.lock().unwrap().get(key).cloned()
    }

    fn len(&self) -> usize {
        self.entries.lock().unwrap().len()
    }
}

/// 按当前 namespace 前缀写入，模拟 Go namespaced Put。
fn put_namespaced(client: &mut NamespacedClient<SharedKv>, key: &str, value: &str) {
    let prefix = std::str::from_utf8(client.namespace_prefix()).unwrap();
    client
        .inner()
        .put(format!("{prefix}{key}"), value.to_owned());
}

/// 构造未加前缀的 SharedKv 与 NamespacedClient。
fn test_setup_original() -> (SharedKv, NamespacedClient<SharedKv>) {
    let unprefixed_kv = SharedKv::default();
    let client = NamespacedClient::new(unprefixed_kv.clone());
    (unprefixed_kv, client)
}

#[test]
/// 设置 namespace 后 Put 应写入 `prefix+key`，且仅一条记录。
fn test_set_etcd_cli_by_namespace() {
    let (unprefixed_kv, mut client) = test_setup_original();

    let namespace_prefix = "testNamespace/";
    let key = "testkey";
    let value = "test";

    SetEtcdCliByNamespace(&mut client, namespace_prefix);
    put_namespaced(&mut client, key, value);

    assert_eq!(
        unprefixed_kv.get("testNamespace/testkey"),
        Some("test".to_owned())
    );
    assert_eq!(unprefixed_kv.len(), 1);
}

#[tokio::test]
#[ignore = "requires ASTER_ETCD_TEST_ENDPOINT for a real etcd server"]
async fn namespaced_real_kv_roundtrip_keeps_binary_keys_and_values() {
    let endpoint = std::env::var("ASTER_ETCD_TEST_ENDPOINT").unwrap();
    let mut raw = etcd_client::Client::connect([endpoint], None)
        .await
        .unwrap();
    let mut client = crate::NamespacedClient::new(raw.clone());
    crate::SetEtcdCliByNamespace(&mut client, "/keyspaces/tidb/48");
    client
        .put(vec![b'/', 0, 255], vec![0, 255], None)
        .await
        .unwrap();
    assert_eq!(
        client.get(vec![b'/', 0, 255], false).await.unwrap(),
        vec![(vec![b'/', 0, 255], vec![0, 255])]
    );
    let mut key = b"/keyspaces/tidb/48/".to_vec();
    key.extend([0, 255]);
    assert_eq!(
        raw.get(key.clone(), None).await.unwrap().kvs()[0].value(),
        [0, 255]
    );
    raw.delete(key, None).await.unwrap();
}

#[derive(Clone, Default)]
struct EtcdCompatibilityFixture {
    stored: Arc<Mutex<Option<PbKeyValue>>>,
}

fn unsupported<T>(operation: &str) -> Result<Response<T>, Status> {
    Err(Status::unimplemented(format!(
        "{operation} is outside this compatibility fixture"
    )))
}

#[tonic::async_trait]
impl PbKvService for EtcdCompatibilityFixture {
    async fn range(
        &self,
        _request: Request<PbRangeRequest>,
    ) -> Result<Response<PbRangeResponse>, Status> {
        unsupported("range")
    }

    async fn put(&self, request: Request<PbPutRequest>) -> Result<Response<PbPutResponse>, Status> {
        let request = request.into_inner();
        let revision = 1;
        *self.stored.lock().unwrap() = Some(PbKeyValue {
            key: request.key,
            create_revision: revision,
            mod_revision: revision,
            version: 1,
            value: request.value,
            lease: request.lease,
        });
        Ok(Response::new(PbPutResponse {
            header: Some(PbResponseHeader {
                revision,
                ..Default::default()
            }),
            prev_kv: None,
        }))
    }

    async fn delete_range(
        &self,
        _request: Request<PbDeleteRequest>,
    ) -> Result<Response<PbDeleteResponse>, Status> {
        unsupported("delete_range")
    }

    async fn txn(
        &self,
        _request: Request<PbTxnRequest>,
    ) -> Result<Response<PbTxnResponse>, Status> {
        unsupported("txn")
    }

    async fn compact(
        &self,
        _request: Request<PbCompactionRequest>,
    ) -> Result<Response<PbCompactionResponse>, Status> {
        unsupported("compact")
    }
}

#[tonic::async_trait]
impl PbWatchService for EtcdCompatibilityFixture {
    type WatchStream = Pin<Box<dyn Stream<Item = Result<PbWatchResponse, Status>> + Send>>;

    async fn watch(
        &self,
        request: Request<tonic::Streaming<PbWatchRequest>>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        let mut requests = request.into_inner();
        let request = requests
            .next()
            .await
            .ok_or_else(|| Status::invalid_argument("missing watch request"))??;
        let PbWatchRequestUnion::CreateRequest(create) = request
            .request_union
            .ok_or_else(|| Status::invalid_argument("missing watch request union"))?
        else {
            return Err(Status::invalid_argument("expected watch create request"));
        };
        let kv = self
            .stored
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| Status::failed_precondition("put must precede watch"))?;
        if create.key != kv.key || create.start_revision > kv.mod_revision {
            return Err(Status::out_of_range(
                "requested revision has no matching event",
            ));
        }
        let response = PbWatchResponse {
            header: Some(PbResponseHeader {
                revision: kv.mod_revision,
                ..Default::default()
            }),
            watch_id: 1,
            created: true,
            events: vec![PbEvent {
                r#type: 0,
                kv: Some(kv),
                prev_kv: None,
            }],
            ..Default::default()
        };
        Ok(Response::new(Box::pin(tokio_stream::iter([Ok(response)]))))
    }
}

#[tokio::test]
async fn TestEtcdOpenTelemetryCompatibility() {
    let fixture = EtcdCompatibilityFixture::default();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        Server::builder()
            .add_service(PbKvServer::new(fixture.clone()))
            .add_service(PbWatchServer::new(fixture))
            .serve_with_incoming_shutdown(TcpListenerStream::new(listener), async {
                let _ = shutdown_rx.await;
            })
            .await
            .unwrap();
    });

    let mut client = Client::connect([format!("http://{address}")], None)
        .await
        .unwrap();
    let put_response = client
        .put("otel-compatibility", "value", None)
        .await
        .unwrap();
    let revision = put_response.header().unwrap().revision();

    let mut watch = client
        .watch(
            "otel-compatibility",
            Some(WatchOptions::new().with_start_revision(revision)),
        )
        .await
        .unwrap();
    let watch_response = tokio::time::timeout(Duration::from_secs(10), watch.message())
        .await
        .expect("watch timed out")
        .unwrap()
        .expect("watch stream closed before delivering the put event");
    assert_eq!(watch_response.events().len(), 1);
    assert_eq!(watch_response.events()[0].kv().unwrap().value(), b"value");

    drop(watch);
    drop(client);
    shutdown_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("test server shutdown timed out")
        .unwrap();
}
