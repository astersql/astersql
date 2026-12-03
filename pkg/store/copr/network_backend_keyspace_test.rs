// Copyright 2026 AsterSQL.

use super::*;
use futures_util::SinkExt;
use grpcio::{
    Marshaller, Method, MethodType, RpcContext, ServerBuilder, ServerCredentials, ServiceBuilder,
    WriteFlags,
};
use std::sync::mpsc;

fn method<Req: protobuf::Message, Resp: protobuf::Message>(
    ty: MethodType,
    name: &'static str,
) -> Method<Req, Resp> {
    Method {
        ty,
        name,
        req_mar: Marshaller {
            ser: grpcio::pb_ser,
            de: grpcio::pb_de,
        },
        resp_mar: Marshaller {
            ser: grpcio::pb_ser,
            de: grpcio::pb_de,
        },
    }
}

fn record_header(ctx: &RpcContext<'_>, sender: &mpsc::Sender<Option<String>>) {
    let value = ctx
        .request_headers()
        .iter()
        .find(|(key, _)| *key == "tikv-keyspace-id")
        .map(|(_, value)| String::from_utf8(value.to_vec()).unwrap());
    sender.send(value).unwrap();
}

#[test]
fn coprocessor_wire_sends_keyspace_metadata_on_unary_and_streams() {
    let environment = Arc::new(Environment::new(2));
    let channels = Arc::new(ChannelFactory::new(environment.clone(), None).unwrap());
    let (sent, received) = mpsc::channel();
    let unary_headers = sent.clone();
    let stream_headers = sent.clone();
    let service = ServiceBuilder::new()
        .add_unary_handler(
            &method::<coprocessorpb::Request, coprocessorpb::Response>(
                MethodType::Unary,
                "/tikvpb.Tikv/Coprocessor",
            ),
            move |ctx, _, sink| {
                record_header(&ctx, &unary_headers);
                ctx.spawn(
                    async move { sink.success(coprocessorpb::Response::new()).await.unwrap() },
                );
            },
        )
        .add_server_streaming_handler(
            &method::<coprocessorpb::Request, coprocessorpb::Response>(
                MethodType::ServerStreaming,
                "/tikvpb.Tikv/CoprocessorStream",
            ),
            move |ctx, _, mut sink| {
                record_header(&ctx, &stream_headers);
                ctx.spawn(async move {
                    sink.send((coprocessorpb::Response::new(), WriteFlags::default()))
                        .await
                        .unwrap();
                    sink.close().await.unwrap();
                });
            },
        )
        .add_server_streaming_handler(
            &method::<coprocessorpb::BatchRequest, coprocessorpb::BatchResponse>(
                MethodType::ServerStreaming,
                "/tikvpb.Tikv/BatchCoprocessor",
            ),
            move |ctx, _, mut sink| {
                record_header(&ctx, &sent);
                ctx.spawn(async move {
                    sink.send((coprocessorpb::BatchResponse::new(), WriteFlags::default()))
                        .await
                        .unwrap();
                    sink.close().await.unwrap();
                });
            },
        )
        .build();
    let mut server = ServerBuilder::new(environment.clone())
        .register_service(service)
        .build()
        .unwrap();
    let port = server
        .add_listening_port("127.0.0.1:0", ServerCredentials::insecure())
        .unwrap();
    server.start();
    let address = format!("127.0.0.1:{port}");
    let request = StandardCoprocessorRequest {
        address: address.clone(),
        region: RegionVerId::new(1, 1, 1),
        peer: None,
        wire: Default::default(),
    };
    let timeout = Duration::from_secs(3);

    for (codec, expected) in [
        (KeyCodec::v2("tenant".into(), 42).unwrap(), Some("42")),
        (KeyCodec::v2("DEFAULT".into(), 0).unwrap(), Some("0")),
        (KeyCodec::v1(), None),
    ] {
        let transport = GrpcStandardCoprocessorTransport::new(
            environment.clone(),
            channels.clone(),
            Arc::new(codec),
        );
        transport.send_unary(&request, timeout).unwrap();
        let mut stream = transport.send_stream(&request, timeout).unwrap();
        assert!(stream.next().unwrap().is_some());
        assert!(stream.next().unwrap().is_none());
        let batch = transport
            .send_batch(&address, &coprocessorpb::BatchRequest::new(), timeout)
            .unwrap();
        assert_eq!(batch.len(), 1);
        transport.close_address(&address).unwrap();
        transport.send_unary(&request, timeout).unwrap();

        for rpc in [
            "Coprocessor",
            "CoprocessorStream",
            "BatchCoprocessor",
            "Coprocessor after reconnect",
        ] {
            assert_eq!(
                received.recv_timeout(timeout).unwrap().as_deref(),
                expected,
                "{rpc}"
            );
        }
    }

    block_on(server.shutdown()).unwrap();
}

fn mock_store(
    id: u64,
    engine: &str,
    keyspace: Option<&str>,
    state: metapb::StoreState,
) -> metapb::Store {
    let label = |key: &str, value: &str| {
        let mut label = metapb::StoreLabel::new();
        label.set_key(key.into());
        label.set_value(value.into());
        label
    };
    let mut labels = vec![label("engine", engine)];
    if let Some(keyspace) = keyspace {
        labels.push(label("keyspace", keyspace));
    }
    let mut store = metapb::Store::new();
    store.set_id(id);
    store.set_address(format!("store{id}:3930"));
    store.set_state(state);
    store.set_labels(labels.into());
    store
}

#[test]
fn compute_stores_use_the_enabled_keyspace_name_reported_by_pd() {
    let environment = Arc::new(Environment::new(2));
    let channels = Arc::new(ChannelFactory::new(environment.clone(), None).unwrap());
    let mut header = pdpb::ResponseHeader::new();
    header.set_cluster_id(1);
    let member_header = header.clone();
    let keyspace_header = header.clone();
    let service = ServiceBuilder::new()
        .add_unary_handler(
            &method::<pdpb::GetMembersRequest, pdpb::GetMembersResponse>(
                MethodType::Unary,
                "/pdpb.PD/GetMembers",
            ),
            move |ctx, _, sink| {
                let mut response = pdpb::GetMembersResponse::new();
                response.set_header(member_header.clone());
                ctx.spawn(async move { sink.success(response).await.unwrap() });
            },
        )
        .add_unary_handler(
            &method::<keyspacepb::LoadKeyspaceRequest, keyspacepb::LoadKeyspaceResponse>(
                MethodType::Unary,
                "/keyspacepb.Keyspace/LoadKeyspace",
            ),
            move |ctx, req, sink| {
                let mut response = keyspacepb::LoadKeyspaceResponse::new();
                response.set_header(keyspace_header.clone());
                let mut meta = keyspacepb::KeyspaceMeta::new();
                meta.set_id(42);
                meta.set_name("KS1".into());
                if req.get_name() == "disabled" {
                    meta.set_state(keyspacepb::KeyspaceState::Disabled);
                } else {
                    assert_eq!(req.get_name(), "alias");
                }
                response.set_keyspace(meta);
                ctx.spawn(async move { sink.success(response).await.unwrap() });
            },
        )
        .add_unary_handler(
            &method::<pdpb::GetAllStoresRequest, pdpb::GetAllStoresResponse>(
                MethodType::Unary,
                "/pdpb.PD/GetAllStores",
            ),
            move |ctx, req, sink| {
                assert_eq!(req.get_header().get_cluster_id(), 1);
                let mut response = pdpb::GetAllStoresResponse::new();
                response.set_header(header.clone());
                use metapb::StoreState::{Offline, Up};
                response.set_stores(
                    vec![
                        mock_store(1, "tiflash_compute", None, Up),
                        mock_store(2, "tiflash_compute", Some("KS1"), Up),
                        mock_store(3, "tiflash_compute", Some("KS2"), Up),
                        mock_store(4, "tiflash_compute", Some(""), Up),
                        mock_store(5, "tiflash_compute", Some("KS1"), Offline),
                        mock_store(6, "tiflash", Some("KS1"), Up),
                    ]
                    .into(),
                );
                ctx.spawn(async move { sink.success(response).await.unwrap() });
            },
        )
        .build();
    let mut server = ServerBuilder::new(environment)
        .register_service(service)
        .build()
        .unwrap();
    let port = server
        .add_listening_port("127.0.0.1:0", ServerCredentials::insecure())
        .unwrap();
    server.start();
    let endpoints = [format!("127.0.0.1:{port}")];
    let connect = |keyspace| {
        GrpcRegionMetadataTransport::connect(
            &endpoints,
            channels.clone(),
            Duration::from_secs(3),
            keyspace,
        )
    };

    for (name, expected) in [("", vec![1, 2, 3, 4]), ("alias", vec![1, 2, 4])] {
        let backend = NetworkRegionBackend {
            metadata: Arc::new(connect(name).unwrap()),
        };
        let stores = backend.compute_stores().unwrap();
        assert_eq!(
            stores.into_iter().map(|store| store.id).collect::<Vec<_>>(),
            expected
        );
    }
    let error = connect("disabled").err().expect("disabled keyspace");
    assert!(
        error
            .to_string()
            .contains("keyspace \"KS1\" is not enabled")
    );

    block_on(server.shutdown()).unwrap();
}
