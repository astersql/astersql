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
