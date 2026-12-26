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

use super::{
    NewTOSStorage,
    credential::{Credentials, Key, Source, decode},
    store_test::*,
    transport::Operation,
};
use crate::parse::S3;
use chrono::Utc;
use std::{
    io::Write,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use storeapi::Context;

fn temporary() -> Key {
    Key {
        id: "id".into(),
        secret: "secret".into(),
        token: "token".into(),
        expiry: Some(Utc::now() + chrono::Duration::seconds(600)),
    }
}
fn sts_body() -> String {
    let expiry = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    serde_json::json!({"Result":{"Credentials":{"AccessKeyId":"assumed","SecretAccessKey":"secret","SessionToken":"token","Expiration":expiry,"ExpiredTime":expiry}}}).to_string()
}

#[test]
fn TestCredentialSources() {
    let http = options(|_| panic!()).tos_transport.unwrap();
    let ctx = Context::default();
    let env = |k: &str| format!("env-{k}");
    let source = Source::from_env(&backend(), http.clone(), env).unwrap();
    assert_eq!(source.fetch(&ctx).unwrap().id, "test-id");
    let source = Source::from_env(&S3::default(), http.clone(), env).unwrap();
    let k = source.fetch(&ctx).unwrap();
    assert_eq!(k.id, "env-TOS_ACCESS_KEY");
    assert_eq!(k.secret, "env-TOS_SECRET_KEY");
    assert_eq!(k.token, "env-TOS_SECURITY_TOKEN");
    for q in [
        S3 {
            access_key: "partial".into(),
            ..Default::default()
        },
        S3 {
            session_token: "partial".into(),
            ..Default::default()
        },
        S3 {
            secret_access_key: " ".into(),
            ..backend()
        },
    ] {
        assert!(Source::from_env(&q, http.clone(), env).is_err());
    }
    assert!(Source::from_env(&S3::default(), http.clone(), |_| String::new()).is_err());
    assert!(
        Source::from_env(&S3::default(), http, |k| {
            if k.starts_with("VOLCENGINE_OIDC_") {
                "http://insecure".into()
            } else {
                String::new()
            }
        })
        .is_err()
    );
}

#[test]
fn TestOIDCExchange() {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    writeln!(file, " oidc-value ").unwrap();
    let n = Arc::new(AtomicUsize::new(0));
    let calls = n.clone();
    let http = options(move |req| {
        let i = calls.fetch_add(1, Ordering::SeqCst);
        if i < 3 {
            assert_eq!(
                req.url().as_str(),
                "https://sts.test/?Action=AssumeRoleWithOIDC&Version=2018-01-01"
            );
            let body = std::str::from_utf8(req.body().unwrap().as_bytes().unwrap()).unwrap();
            assert!(
                body.contains("OIDCToken=oidc-value")
                    && body.contains("Policy=policy")
                    && body.contains("RoleTrn=base")
            );
            if i < 2 {
                return response([429, 503][i], "");
            }
        } else {
            assert_eq!(req.headers()["x-security-token"], "token");
            assert_eq!(req.method(), http::Method::POST);
            assert_eq!(
                req.url().query(),
                Some("Action=AssumeRole&Version=2018-01-01")
            );
            assert!(
                std::str::from_utf8(req.body().unwrap().as_bytes().unwrap())
                    .unwrap()
                    .contains("RoleTrn=target")
            );
        }
        response(200, &sts_body())
    })
    .tos_transport
    .unwrap();
    let q = S3 {
        region: "cn-beijing".into(),
        role_arn: "target".into(),
        ..Default::default()
    };
    let source = Source::from_env(&q, http, |k| match k {
        "VOLCENGINE_OIDC_TOKEN_FILE" => file.path().to_str().unwrap().into(),
        "VOLCENGINE_OIDC_ROLE_TRN" => "base".into(),
        "VOLCENGINE_OIDC_ROLE_POLICY" => "policy".into(),
        "VOLCENGINE_OIDC_STS_ENDPOINT" => "sts.test".into(),
        _ => String::new(),
    })
    .unwrap();
    let ctx = Context::default();
    assert_eq!(source.fetch(&ctx).unwrap().id, "assumed");
    assert_eq!(n.load(Ordering::SeqCst), 4);
    let error_body = serde_json::json!({"ResponseMetadata":{
        "RequestId":"req-1",
        "Error":{"Code":"InvalidToken","Message":"private-value"}
    }});
    for (status, body) in [
        (200, " ".repeat(65537)),
        (200, error_body.to_string()),
        (403, "private-value".into()),
        (307, "private-value".into()),
        (200, "{}".into()),
    ] {
        let e = decode(&ctx, response(status, &body), true)
            .err()
            .unwrap()
            .to_string();
        assert!(!e.contains("private-value"));
        if body.contains("InvalidToken") {
            assert!(e.contains("InvalidToken") && e.contains("req-1"))
        }
    }
}

#[test]
fn TestAssumeRole() {
    for forward in [true, false] {
        let mut opts = options(|req| {
            assert_eq!(
                req.url().host_str(),
                Some("sts.cn-beijing.volcengineapi.com")
            );
            assert_eq!(req.headers()["x-security-token"], "test-token");
            assert!(
                req.headers()["authorization"]
                    .to_str()
                    .unwrap()
                    .starts_with("HMAC-SHA256 Credential=test-id/")
            );
            response(200, &sts_body())
        });
        opts.send_credentials = forward;
        let mut q = S3 {
            region: String::new(),
            endpoint: "https://tos-cn-beijing.volces.com".into(),
            role_arn: "role".into(),
            ..backend()
        };
        let _s = NewTOSStorage(&Default::default(), &mut q, &opts).unwrap();
        if forward {
            assert_eq!(
                [
                    q.access_key.as_str(),
                    &q.secret_access_key,
                    &q.session_token,
                    &q.region,
                    &q.role_arn
                ],
                ["assumed", "secret", "token", "cn-beijing", ""]
            );
            let _consumer =
                NewTOSStorage(&Default::default(), &mut q, &options(|_| panic!())).unwrap();
        } else {
            assert!(
                q.access_key.is_empty()
                    && q.secret_access_key.is_empty()
                    && q.session_token.is_empty()
            );
            assert_eq!(q.role_arn, "role");
        }
    }
}

#[test]
fn TestCredentialRefresh() {
    for fail in [true, false] {
        let count = Arc::new(AtomicUsize::new(0));
        let n = count.clone();
        let cache = Credentials::cache(
            Key::default(),
            Some(Box::new(move |_| {
                let i = n.fetch_add(1, Ordering::SeqCst);
                if fail && i == 1 {
                    anyhow::bail!("STS unavailable")
                }
                Ok(temporary())
            })),
        );
        let ctx = Context::default();
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| assert_eq!(cache.resolve(&ctx, None).unwrap().id, "id"));
            }
        });
        assert_eq!(count.load(Ordering::SeqCst), 1);
        cache.age(301);
        let ttl = Some(Duration::from_secs(3600));
        assert_eq!(cache.resolve(&ctx, ttl).is_err(), fail);
        assert!(cache.resolve(&ctx, ttl).is_ok());
        assert_eq!(count.load(Ordering::SeqCst), 2);
        cache.close();
        assert!(cache.resolve(&ctx, None).is_err());
    }
    let n = Arc::new(AtomicUsize::new(0));
    let calls = n.clone();
    let cache = Credentials::cache(
        Key::default(),
        Some(Box::new(move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            panic!("private-value")
        })),
    );
    for _ in 0..2 {
        let err = cache.resolve(&Default::default(), None).err().unwrap();
        assert!(err.to_string().contains("refresh panicked"));
    }
    assert_eq!(n.load(Ordering::SeqCst), 1);
}

#[test]
fn close_cancels_shared_refresh_and_waits() {
    let (tx, rx) = std::sync::mpsc::channel();
    let cache = Credentials::cache(
        Key::default(),
        Some(Box::new(move |ctx| {
            tx.send(()).unwrap();
            while !ctx.is_cancelled() {
                std::thread::sleep(Duration::from_millis(1))
            }
            tx.send(()).unwrap();
            anyhow::bail!("cancelled")
        })),
    );
    let waiter = cache.clone();
    let ctx = Context::default();
    let c = ctx.clone();
    let join = std::thread::spawn(move || waiter.resolve(&c, None));
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    ctx.cancel();
    assert!(join.join().unwrap().is_err());
    assert!(rx.try_recv().is_err());
    cache.close();
    rx.try_recv().unwrap();
}

#[test]
fn TestCredentialGuard() {
    let expired = Key {
        expiry: Some(Utc::now()),
        ..temporary()
    };
    for key in [Key::default(), expired] {
        for ttl in [None, Some(Duration::from_secs(60))] {
            let op = Operation::new("GET", "https://bucket.example/".parse().unwrap());
            assert!(op.sign(&key, "cn-beijing", false, ttl).is_err());
        }
    }
}

#[test]
fn assume_role_failure_retains_status_through_backoff() {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let http=options(move|_|{
        count.fetch_add(1,Ordering::SeqCst);
        response(503,r#"{"ResponseMetadata":{"RequestId":"r1","Error":{"Code":"Busy","Message":"private-value"}}}"#)
    }).tos_transport.unwrap();
    let cache = Credentials::new(
        Source::new(
            &S3 {
                role_arn: "role".into(),
                ..backend()
            },
            http,
        )
        .unwrap(),
    );
    for _ in 0..2 {
        let err = cache.resolve(&Default::default(), None).err().unwrap();
        assert!(
            err.downcast_ref::<super::StatusError>()
                .unwrap()
                .retryable()
        );
        assert!(err.to_string().contains("Busy") && !err.to_string().contains("private-value"));
    }
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    cache.close();
}
