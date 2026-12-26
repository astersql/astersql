// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//	http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::{NewTOSStorage, StatusError, store_test::*};
use crate::storage::{Storage, WriterOption};
use reqwest::{Request, Response};
use s3like::PrefixClient;
use std::{
    io::{self, Read},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use storeapi::Context;

#[test]
fn TestObjectRequests() {
    let ctx = Context::default();
    let mut q = backend();
    q.sse = "kms".into();
    q.sse_kms_key_id = "key-id".into();
    q.acl = "private".into();
    q.storage_class = "STANDARD".into();
    let opts = options(|req| {
        let url = req.url();
        match (req.method().as_str(), url.path()) {
            ("GET", "/backup/a") => {
                assert_eq!(req.headers()["range"], "bytes=1-2");
                let mut r = response(206, "bc");
                r.headers_mut()
                    .insert("content-range", "bytes 1-2/4".parse().unwrap());
                r
            }
            ("GET", "/backup/full") => {
                assert!(!req.headers().contains_key("range"));
                response(200, "abcd")
            }
            ("PUT", p) => {
                assert_eq!(req.headers()["x-tos-server-side-encryption"], "kms");
                assert_eq!(
                    req.headers()["x-tos-server-side-encryption-kms-key-id"],
                    "key-id"
                );
                assert_eq!(req.headers()["x-tos-storage-class"], "STANDARD");
                assert_eq!(req.headers()["x-tos-acl"], "private");
                if p.ends_with("copied") {
                    assert_eq!(req.headers()["x-tos-copy-source"], "/source/src%2Fkey");
                } else {
                    assert_eq!(req.headers()["content-length"], "0");
                    assert!(!req.headers().contains_key("transfer-encoding"))
                }
                response(200, r#"{"ETag":"copied"}"#)
            }
            ("HEAD", _) => {
                let mut r = response(200, "");
                r.headers_mut()
                    .insert("x-tos-replication-status", "COMPLETE".parse().unwrap());
                r
            }
            ("GET", "/") => {
                let params = url
                    .query_pairs()
                    .collect::<std::collections::HashMap<_, _>>();
                assert_eq!(params["prefix"], "backup/pre");
                assert_eq!(params["start-after"], "backup/a");
                assert_eq!(params["continuation-token"], "resume");
                assert_eq!(params["max-keys"], "2");
                response(
                    200,
                    r#"{"IsTruncated":true,"NextContinuationToken":"more","Contents":[{"Key":"backup/prefix","Size":12}]}"#,
                )
            }
            ("POST", "/") => {
                assert!(url.query().unwrap().contains("delete"));
                let v: serde_json::Value =
                    serde_json::from_slice(req.body().unwrap().as_bytes().unwrap()).unwrap();
                assert_eq!(
                    v["Objects"],
                    serde_json::json!([{"Key":"backup/a"},{"Key":"backup/b"}])
                );
                response(
                    200,
                    r#"{"Error":[{"Key":"backup/b","Code":"AccessDenied","Message":"private-value"}]}"#,
                )
            }
            _ => panic!("unexpected request"),
        }
    });
    let s = NewTOSStorage(&Default::default(), &mut q, &opts).unwrap();
    let c = &s.client;
    let mut out = c.GetObject(&ctx, "a", 1, 3).unwrap().unwrap();
    assert_eq!(out.ContentRange.as_deref(), Some("bytes 1-2/4"));
    let mut data = vec![];
    out.Body.read_to_end(&mut data).unwrap();
    assert_eq!(data, b"bc");
    assert_eq!(
        c.GetObject(&ctx, "full", 0, 0)
            .unwrap()
            .unwrap()
            .ContentLength,
        Some(4)
    );
    c.PutObject(&ctx, "empty", &[]).unwrap();
    c.MultipartWriter(&ctx, "empty")
        .unwrap()
        .unwrap()
        .close(&ctx)
        .unwrap();
    assert_eq!(
        c.HeadObject(&ctx, "a").unwrap().unwrap().ReplicationStatus,
        "COMPLETE"
    );
    let list = c
        .ListObjects(&ctx, "pre", "a", Some("resume"), 2)
        .unwrap()
        .unwrap();
    assert_eq!(list.NextContinuationToken.as_deref(), Some("more"));
    assert!(list.IsTruncated);
    assert_eq!(
        list.Objects,
        vec![s3like::Object {
            Key: "backup/prefix".into(),
            Size: 12
        }]
    );
    c.CopyObject(
        &ctx,
        &s3like::CopyInput {
            FromLoc: storeapi::NewBucketPrefix("source", "src"),
            FromKey: "key".into(),
            ToKey: "copied".into(),
        },
    )
    .unwrap();
    let err = c
        .DeleteObjects(&ctx, &["a".into(), "b".into()])
        .unwrap_err()
        .to_string();
    assert!(err.contains("AccessDenied") && !err.contains("private-value"));
    for body in [
        r#"{"IsTruncated":true}"#,
        r#"{"IsTruncated":true,"NextContinuationToken":"resume"}"#,
        r#"{"Contents":"#,
    ] {
        let s = store(move |_| response(200, body));
        let err = s
            .client
            .ListObjects(&ctx, "private-value", "", Some("resume"), 1)
            .err()
            .unwrap();
        assert!(!err.to_string().contains("private-value"));
    }
}

#[test]
fn TestPermissionRequests() {
    let ctx = Context::default();
    let s = store(|_| response(404, ""));
    assert!(!s.client.IsObjectExists(&ctx, "absent").unwrap());
    s.client.CheckGetObject(&ctx).unwrap();
    assert_eq!(
        s.client.CheckBucketExistence(&ctx).unwrap_err().to_string(),
        s3like::ErrNoSuchBucket
    );
    let s = store(|_| {
        let mut r = response(403, "");
        r.headers_mut()
            .insert("x-tos-ec", "0006-00000001".parse().unwrap());
        r
    });
    assert!(s.client.IsObjectExists(&ctx, "absent").is_err());
    assert!(s.client.CheckGetObject(&ctx).is_err());
    let calls = Arc::new(Mutex::new(vec![]));
    let seen = calls.clone();
    let s = store(move |req| {
        seen.lock()
            .unwrap()
            .push((req.method().to_string(), req.url().path().to_owned()));
        response(403, "private-value")
    });
    assert!(s.client.CheckPutAndDeleteObject(&ctx).is_err());
    let seen = calls.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].0, "PUT");
    assert_eq!(seen[1].0, "DELETE");
    assert_eq!(seen[0].1, seen[1].1);
    for status in [307, 400, 408, 429, 503] {
        let s = store(move |_| response(status, r#"{"Code":"Error","Message":"private-value"}"#));
        let e = s.client.CheckListObjects(&ctx).unwrap_err();
        assert!(!format!("{e:?}").contains("private-value"));
        assert_eq!(
            e.downcast_ref::<StatusError>().unwrap().retryable(),
            matches!(status, 408 | 429 | 503)
        );
    }
}

fn multipart(req: Request) -> Response {
    let params = req
        .url()
        .query_pairs()
        .collect::<std::collections::HashMap<_, _>>();
    if params.contains_key("uploads") {
        return response(200, r#"{"UploadId":"id"}"#);
    }
    if let Some(n) = params.get("partNumber") {
        let mut r = response(200, "");
        r.headers_mut()
            .insert("etag", format!("etag-{n}").parse().unwrap());
        return r;
    }
    if req.method() == http::Method::POST {
        let v: serde_json::Value =
            serde_json::from_slice(req.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(
            v["Parts"],
            serde_json::json!([{"PartNumber":1,"ETag":"etag-1"},{"PartNumber":2,"ETag":"etag-2"}])
        );
        return response(200, r#"{"ETag":"complete"}"#);
    }
    panic!("unexpected multipart operation")
}
#[test]
fn TestMultipartWriter() {
    use super::multipart::Upload;
    assert_eq!(
        Upload::next_number(storeapi::MaxUploadParts - 1).unwrap(),
        storeapi::MaxUploadParts
    );
    assert!(
        Upload::next_number(storeapi::MaxUploadParts)
            .unwrap_err()
            .is::<storeapi::ExceedMaxUploadParts>()
    );
    let ctx = Context::default();
    let s = store(multipart);
    let mut w = s.client.MultipartWriter(&ctx, "a").unwrap().unwrap();
    assert_eq!(w.write(&ctx, b"").unwrap(), 0);
    assert_eq!(w.write(&ctx, b"abc").unwrap(), 3);
    assert_eq!(w.write(&ctx, b"d").unwrap(), 1);
    w.close(&ctx).unwrap();
}
#[test]
fn TestMultipartUploader() {
    let ctx = Context::default();
    for n in 0..=3 {
        let s = store(move |req| {
            assert_eq!(req.method(), http::Method::PUT);
            assert!(req.url().query().is_none());
            assert_eq!(req.body().unwrap().as_bytes().unwrap().len(), n);
            response(200, "")
        });
        s.client
            .MultipartUploader("x", 3, 2)
            .unwrap()
            .Upload(&ctx, &mut &b"abc"[..n])
            .unwrap();
    }
    let s = store(multipart);
    s.client
        .MultipartUploader("x", 3, 2)
        .unwrap()
        .Upload(&ctx, &mut &b"abcd"[..])
        .unwrap();
    let c = Default::default();
    let mut w = s
        .Create(
            &c,
            "x",
            Some(&WriterOption {
                PartSize: 3,
                Concurrency: 2,
                ..Default::default()
            }),
        )
        .unwrap();
    w.write(&c, b"ab").unwrap();
    w.write(&c, b"cd").unwrap();
    w.close(&c).unwrap();
}
#[test]
fn TestMultipartAbort() {
    for failure in ["part", "completion", "cancel"] {
        let aborted = Arc::new(AtomicUsize::new(0));
        let count = aborted.clone();
        let s = store(move |req| {
            if req.method() == http::Method::DELETE {
                count.fetch_add(1, Ordering::SeqCst);
                return response(204, "");
            }
            if failure == "part" && req.method() == http::Method::PUT {
                return response(503, "private-value");
            }
            if failure == "completion"
                && req.url().query().unwrap().contains("uploadId")
                && req.method() == http::Method::POST
            {
                return response(200, "{}");
            }
            multipart(req)
        });
        let ctx = Context::default();
        let mut w = s.client.MultipartWriter(&ctx, "a").unwrap().unwrap();
        assert_eq!(w.write(&ctx, b"abc").is_err(), failure == "part");
        if failure == "cancel" {
            ctx.cancel()
        }
        assert!(w.close(&ctx).is_err());
        assert_eq!(aborted.load(Ordering::SeqCst), 1);
    }
}
#[test]
fn TestPartFailureUnblocksStream() {
    let (tx, rx) = std::sync::mpsc::channel();
    let s = store(move |req| match req.method().as_str() {
        "PUT" => {
            tx.send(()).unwrap();
            response(403, "private-value")
        }
        "DELETE" => response(204, ""),
        _ => multipart(req),
    });
    let ctx = Default::default();
    let mut w = s
        .Create(
            &ctx,
            "a",
            Some(&WriterOption {
                PartSize: 2,
                Concurrency: 2,
                ..Default::default()
            }),
        )
        .unwrap();
    let first = w.write(&ctx, b"abc");
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let err = first.and_then(|_| w.close(&ctx).map(|_| 0)).unwrap_err();
    assert!(err.to_string().contains("UploadPart"));
}
#[test]
fn TestTruncatedMultipartInput() {
    struct Truncated;
    impl Read for Truncated {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::UnexpectedEof.into())
        }
    }
    for len in [0, 2, 3, 4] {
        let s = store(|req| {
            if req.method() == http::Method::DELETE {
                response(204, "")
            } else {
                multipart(req)
            }
        });
        let mut reader = (&b"abcd"[..len]).chain(Truncated);
        let e = s
            .client
            .MultipartUploader("a", 3, 2)
            .unwrap()
            .Upload(&Context::default(), &mut reader)
            .unwrap_err();
        assert_eq!(
            e.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }
}

#[test]
fn native_copy_uses_source_bucket_and_destination_credentials() {
    use crate::storage::CopySpec;
    let source = Arc::new(store(|_| panic!("source must not receive a request")));
    let mut q = backend();
    q.bucket = "destination".into();
    q.prefix = "other".into();
    q.access_key = "destination-id".into();
    let opts = options(|req| {
        assert_eq!(req.url().path(), "/other/to");
        assert_eq!(req.headers()["x-tos-copy-source"], "/bucket/backup%2Ffrom");
        assert!(
            req.headers()["authorization"]
                .to_str()
                .unwrap()
                .contains("Credential=destination-id/")
        );
        response(200, r#"{"ETag":"copied"}"#)
    });
    let ctx = Default::default();
    let target = NewTOSStorage(&ctx, &mut q, &opts).unwrap();
    target
        .CopyFrom(
            &ctx,
            source,
            &CopySpec {
                from: "from".into(),
                to: "to".into(),
            },
        )
        .unwrap();
}

#[test]
fn tos_transport_failure_hides_request_url() {
    struct Failed;
    impl super::Transport for Failed {
        fn send(&self, _: &Context, _: Request) -> anyhow::Result<Response> {
            Err(io::Error::new(io::ErrorKind::TimedOut, "https://host/private-value").into())
        }
    }
    let opts = crate::storage::Options {
        tos_transport: Some(Arc::new(Failed)),
        ..Default::default()
    };
    let s = NewTOSStorage(&Default::default(), &mut backend(), &opts).unwrap();
    let err = s.client.CheckListObjects(&Default::default()).unwrap_err();
    assert_eq!(
        err.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::TimedOut
    );
    assert!(!format!("{err:?}").contains("private-value"));
}

#[test]
fn reader_error_cancels_inflight_upload_before_abort() {
    struct BlockingPart(std::sync::mpsc::Sender<()>, Arc<AtomicUsize>);
    impl super::Transport for BlockingPart {
        fn send(&self, ctx: &Context, req: Request) -> anyhow::Result<Response> {
            match req.method().as_str() {
                "PUT" => {
                    self.0.send(()).unwrap();
                    let end = std::time::Instant::now() + Duration::from_secs(2);
                    while !ctx.is_cancelled() && std::time::Instant::now() < end {
                        std::thread::sleep(Duration::from_millis(1))
                    }
                    assert!(ctx.is_cancelled());
                    self.1.store(1, Ordering::SeqCst);
                    Ok(response(503, ""))
                }
                "DELETE" => {
                    assert_eq!(self.1.swap(2, Ordering::SeqCst), 1);
                    Ok(response(204, ""))
                }
                _ => Ok(multipart(req)),
            }
        }
    }
    struct BrokenInput(std::sync::mpsc::Receiver<()>);
    impl Read for BrokenInput {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            self.0.recv_timeout(Duration::from_secs(2)).unwrap();
            Err(io::ErrorKind::UnexpectedEof.into())
        }
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let phase = Arc::new(AtomicUsize::new(0));
    let opts = crate::storage::Options {
        tos_transport: Some(Arc::new(BlockingPart(tx, phase.clone()))),
        ..Default::default()
    };
    let s = NewTOSStorage(&Default::default(), &mut backend(), &opts).unwrap();
    let mut r = (&b"abc"[..]).chain(BrokenInput(rx));
    let err = s
        .client
        .MultipartUploader("file", 2, 2)
        .unwrap()
        .Upload(&Context::default(), &mut r)
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::UnexpectedEof
    );
    assert_eq!(phase.load(Ordering::SeqCst), 2);
}
