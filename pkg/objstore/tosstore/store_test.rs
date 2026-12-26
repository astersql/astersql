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

use super::{NewTOSStorage, TOSStore, Transport, store::endpoints};
use crate::{parse::S3, storage::*};
use reqwest::{Request, Response};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

pub(super) fn backend() -> S3 {
    S3 {
        region: "cn-beijing".into(),
        bucket: "bucket".into(),
        prefix: "/backup".into(),
        access_key: "test-id".into(),
        secret_access_key: "test-secret".into(),
        session_token: "test-token".into(),
        ..Default::default()
    }
}
pub(super) fn response(status: u16, body: &str) -> Response {
    http::Response::builder()
        .status(status)
        .header("content-length", body.len())
        .body(body.to_owned())
        .unwrap()
        .into()
}
pub(super) struct Mock<F>(pub F);
impl<F: Fn(Request) -> Response + Send + Sync> Transport for Mock<F> {
    fn send(&self, _: &storeapi::Context, req: Request) -> anyhow::Result<Response> {
        Ok((self.0)(req))
    }
}
pub(super) fn options(f: impl Fn(Request) -> Response + Send + Sync + 'static) -> Options {
    Options {
        tos_transport: Some(Arc::new(Mock(f))),
        ..Default::default()
    }
}
pub(super) fn store(f: impl Fn(Request) -> Response + Send + Sync + 'static) -> TOSStore {
    NewTOSStorage(&Context::default(), &mut backend(), &options(f)).unwrap()
}

#[test]
fn TestEndpointAndRegion() {
    for (raw, input, volc, expected, region) in [
        (
            "",
            "",
            "",
            "https://tos-cn-shanghai.volces.com/",
            "cn-shanghai",
        ),
        (
            "",
            " cn-beijing ",
            "",
            "https://tos-cn-beijing.volces.com/",
            "cn-beijing",
        ),
        (
            "",
            "",
            "cn-beijing",
            "https://tos-cn-beijing.ivolces.com/",
            "cn-beijing",
        ),
        (
            "",
            "cn-shanghai",
            "cn-beijing",
            "https://tos-cn-shanghai.volces.com/",
            "cn-shanghai",
        ),
        (
            "https://custom.example.org:8000",
            "",
            "",
            "https://custom.example.org:8000/",
            "cn-shanghai",
        ),
        (
            "http://tos-cn-beijing.volces.cn/",
            "",
            "",
            "http://tos-cn-beijing.volces.cn/",
            "cn-beijing",
        ),
        (
            "https://tos-cn-beijing.ivolces.cn:8080",
            "",
            "",
            "https://tos-cn-beijing.ivolces.cn:8080/",
            "cn-beijing",
        ),
    ] {
        let (data, public, r) = endpoints(raw, input, volc, "cn-shanghai").unwrap();
        assert_eq!(data.as_str(), expected);
        assert_eq!(public.as_str(), expected.replace(".ivolces.", ".volces."));
        assert_eq!(r, region);
    }
    for (raw, region) in [
        ("", ""),
        ("", "cn--east"),
        ("", "private-value@host"),
        ("https://tos-cn-a.volces.com", "cn-b"),
        ("https://tos-s3-cn-a.volces.com", "cn-a"),
        ("https://b.tos-s3-cn-a.ivolces.com", "cn-a"),
        ("ftp://private-value", "cn-a"),
        ("https://private-value@host", "cn-a"),
        ("https://host/path/private-value", "cn-a"),
        ("https://host?sig=private-value", "cn-a"),
        ("https://host#private-value", "cn-a"),
    ] {
        assert!(
            !format!("{:?}", endpoints(raw, region, "", "").unwrap_err()).contains("private-value")
        );
    }
}

#[test]
fn TestStorageConfig() {
    for i in 0..5 {
        let mut q = backend();
        match i {
            0 => q.profile = "private-value".into(),
            1 => q.sse_kms_encryption_context = "private-value".into(),
            2 => q.role_arn = " ".into(),
            3 => q.external_id = " ".into(),
            _ => {
                q.role_arn = "role".into();
                q.external_id = "private-value".into()
            }
        }
        let old = q.clone();
        let err = NewTOSStorage(&Default::default(), &mut q, &Options::default())
            .err()
            .unwrap();
        assert!(!format!("{err:?}").contains("private-value"));
        assert_eq!(q, old);
    }
    let mut q = backend();
    q.prefix = "reports#old".into();
    let s = NewTOSStorage(&Default::default(), &mut q, &options(|_| panic!())).unwrap();
    assert_eq!(s.URI(), "tos://bucket/reports%23old/");
    assert!(
        q.access_key.is_empty() && q.secret_access_key.is_empty() && q.session_token.is_empty()
    );
    let err = s
        .CopyFrom(
            &Default::default(),
            Arc::new(crate::memstore::NewMemStorage()),
            &CopySpec::default(),
        )
        .unwrap_err();
    assert!(err.to_string().contains("only supports TOS"));
    s.Close();
    s.Close();
}

#[test]
fn TestPermissionsAndPresigning() {
    let ctx = Context::default();
    for suffix in ["ivolces.cn", "ivolces.com", "custom.org"] {
        let mut q = backend();
        q.endpoint = format!("https://tos-cn-beijing.{suffix}");
        let mut opts = options(move |req| {
            assert_eq!(
                req.url().host_str().unwrap(),
                format!("bucket.tos-cn-beijing.{suffix}")
            );
            assert_eq!(req.method(), http::Method::HEAD);
            assert!(
                req.headers()["authorization"]
                    .to_str()
                    .unwrap()
                    .contains("Credential=test-id/")
            );
            assert_eq!(req.headers()["x-tos-security-token"], "test-token");
            response(200, "")
        });
        opts.access_recording = Some(Default::default());
        opts.check_permissions.push(Permission::AccessBuckets);
        let s = NewTOSStorage(&ctx, &mut q, &opts).unwrap();
        assert_eq!(opts.access_recording.unwrap().requests.snapshot(), (1, 0));
        for (ttl, n) in [
            (Duration::from_nanos(1), "1"),
            (Duration::from_secs(604800), "604800"),
        ] {
            let signed = url::Url::parse(&s.PresignFile(&ctx, "a b", ttl).unwrap()).unwrap();
            assert_eq!(signed.path(), "/backup/a%20b");
            assert_eq!(
                signed.host_str().unwrap(),
                format!("bucket.tos-cn-beijing.{}", suffix.trim_start_matches('i'))
            );
            assert!(
                signed
                    .query_pairs()
                    .any(|(k, v)| k == "X-Tos-Expires" && v == n)
            );
            assert!(!signed.as_str().contains("test-secret"));
        }
        for ttl in [
            Duration::ZERO,
            Duration::from_secs(604800) + Duration::from_nanos(1),
        ] {
            assert!(s.PresignFile(&ctx, "a", ttl).is_err())
        }
    }
    for cancel in [false, true] {
        let ctx = Context::default();
        let c = ctx.clone();
        let mut opts = options(move |_| {
            if cancel {
                c.cancel()
            }
            response(403, "test-secret")
        });
        opts.check_permissions.push(Permission::AccessBuckets);
        let mut q = backend();
        let err = NewTOSStorage(&ctx, &mut q, &opts).err().unwrap();
        assert!(!format!("{err:?}").contains("test-secret"));
        assert_eq!(q, backend());
        if cancel {
            assert_eq!(err.to_string(), "context canceled")
        } else {
            assert!(format!("{err:#}").contains("ErrStorageInvalidPermission"))
        }
    }
}

#[test]
fn close_releases_transport_once() {
    #[derive(Default)]
    struct Count(AtomicUsize);
    impl Transport for Count {
        fn send(&self, _: &storeapi::Context, _: Request) -> anyhow::Result<Response> {
            panic!()
        }
        fn close(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let count = Arc::new(Count::default());
    let opts = Options {
        tos_transport: Some(count.clone()),
        ..Default::default()
    };
    let s = NewTOSStorage(&Default::default(), &mut backend(), &opts).unwrap();
    s.Close();
    drop(s);
    assert_eq!(count.0.load(Ordering::SeqCst), 1);
}

#[test]
fn encoded_object_bytes_are_preserved() {
    let s = store(|req| {
        assert!(!req.headers().contains_key("accept-encoding"));
        http::Response::builder()
            .header("content-encoding", "gzip")
            .header("content-length", 4)
            .body(vec![0x1f_u8, 0x8b, 0x08, 0])
            .unwrap()
            .into()
    });
    let ctx = Context::default();
    let mut reader = s.Open(&ctx, "compressed", None).unwrap();
    let mut data = Vec::new();
    std::io::Read::read_to_end(&mut reader, &mut data).unwrap();
    assert_eq!(data, [0x1f, 0x8b, 0x08, 0]);
    reader.close().unwrap();
}
