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

use super::{store::parse_endpoint, transport::*};
use crate::parse::S3;
use anyhow::{Result, anyhow, ensure};
use chrono::{DateTime, Utc};
use s3like::invalid_storage_config as invalid;
use std::{
    io::Read,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};
use storeapi::Context;

#[derive(Clone, Default)]
pub(super) struct Key {
    pub id: String,
    pub secret: String,
    pub token: String,
    pub expiry: Option<DateTime<Utc>>,
}
impl Key {
    pub fn valid(&self) -> bool {
        !self.id.trim().is_empty()
            && !self.secret.trim().is_empty()
            && self.expiry.is_none_or(|d| d > Utc::now())
    }
}

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_default()
}

pub(super) struct Source {
    base: Key,
    region: String,
    role: String,
    oidc: Option<(String, String, String, url::Url)>,
    http: Arc<dyn Transport>,
}
impl Source {
    pub fn new(q: &S3, http: Arc<dyn Transport>) -> Result<Self> {
        Self::from_env(q, http, env)
    }
    pub fn from_env(
        q: &S3,
        http: Arc<dyn Transport>,
        env: impl Fn(&str) -> String,
    ) -> Result<Self> {
        let mut base = Key {
            id: q.access_key.clone(),
            secret: q.secret_access_key.clone(),
            token: q.session_token.clone(),
            expiry: None,
        };
        let empty = |k: &Key| k.id.is_empty() && k.secret.is_empty() && k.token.is_empty();
        if empty(&base) {
            base = Key {
                id: env("TOS_ACCESS_KEY"),
                secret: env("TOS_SECRET_KEY"),
                token: env("TOS_SECURITY_TOKEN"),
                expiry: None,
            }
        }
        let oidc = if empty(&base) {
            let file = env("VOLCENGINE_OIDC_TOKEN_FILE");
            let role = env("VOLCENGINE_OIDC_ROLE_TRN");
            ensure!(
                !file.is_empty() && !role.is_empty(),
                invalid(
                    "TOS requires static credentials or both VOLCENGINE_OIDC_TOKEN_FILE and VOLCENGINE_OIDC_ROLE_TRN"
                )
            );
            let mut host = env("VOLCENGINE_OIDC_STS_ENDPOINT");
            if host.is_empty() {
                host = format!("sts.{}.volcengineapi.com", q.region)
            }
            if !host.contains("://") {
                host = format!("https://{host}")
            }
            let endpoint = parse_endpoint(&host)
                .ok()
                .filter(|u| u.scheme() == "https")
                .ok_or_else(|| invalid("invalid HTTPS OIDC STS endpoint"))?;
            Some((file, role, env("VOLCENGINE_OIDC_ROLE_POLICY"), endpoint))
        } else {
            ensure!(
                base.valid(),
                invalid("TOS static credentials require both access key and secret key")
            );
            None
        };
        Ok(Self {
            base,
            region: q.region.clone(),
            role: q.role_arn.clone(),
            oidc,
            http,
        })
    }
    pub fn fetch(&self, ctx: &Context) -> Result<Key> {
        let mut base = self.base.clone();
        if let Some((file, role, policy, endpoint)) = &self.oidc {
            let raw = std::fs::read_to_string(file).unwrap_or_default();
            ensure!(
                !raw.trim().is_empty(),
                "cannot read OIDC token from VOLCENGINE_OIDC_TOKEN_FILE"
            );
            let mut params = vec![
                ("RoleTrn", role.as_str()),
                ("RoleSessionName", "tidb"),
                ("DurationSeconds", "3600"),
                ("OIDCToken", raw.trim()),
            ];
            if !policy.is_empty() {
                params.push(("Policy", policy))
            }
            let data = url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs(params)
                .finish();
            let mut url = endpoint.clone();
            url.set_query(Some("Action=AssumeRoleWithOIDC&Version=2018-01-01"));
            for attempt in 0..3 {
                let mut req = reqwest::Request::new(http::Method::POST, url.clone());
                req.headers_mut().insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/x-www-form-urlencoded"),
                );
                *req.body_mut() = Some(data.clone().into());
                let resp = send(self.http.as_ref(), ctx, req, "OIDC STS")?;
                if attempt < 2 && matches!(resp.status().as_u16(), 429 | 500..=599) {
                    for _ in 0..(10 << attempt) {
                        ctx.check()?;
                        std::thread::sleep(Duration::from_millis(10))
                    }
                    continue;
                }
                base = decode(ctx, resp, true)?;
                break;
            }
        }
        if self.role.is_empty() {
            return Ok(base);
        }
        let url = parse_endpoint(&format!("https://sts.{}.volcengineapi.com", self.region))?;
        let mut op = Operation::new("POST", url);
        op.params.insert("Action".into(), "AssumeRole".into());
        op.params.insert("Version".into(), "2018-01-01".into());
        op.headers.insert(
            "content-type".into(),
            "application/x-www-form-urlencoded; charset=utf-8".into(),
        );
        op.data = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs([
                ("DurationSeconds", "3600"),
                ("RoleSessionName", "tidb"),
                ("RoleTrn", self.role.as_str()),
            ])
            .finish()
            .into_bytes();
        let req = op.sign(&base, &self.region, true, None)?;
        decode(
            ctx,
            send(self.http.as_ref(), ctx, req, "STS AssumeRole")?,
            false,
        )
    }
}

pub(super) fn decode(ctx: &Context, resp: reqwest::Response, oidc: bool) -> Result<Key> {
    let op = if oidc { "OIDC STS" } else { "STS AssumeRole" };
    let status = resp.status().as_u16();
    let mut bytes = Vec::new();
    Body::new(ctx, resp).take(65537).read_to_end(&mut bytes)?;
    let json = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default();
    let meta = &json["ResponseMetadata"];
    let err = &meta["Error"];
    if status != 200 || !err.is_null() {
        let details = details(&err["Code"], &meta["RequestId"]);
        if status != 200 {
            return Err(StatusError {
                operation: op,
                status,
                details,
            }
            .into());
        }
        return Err(anyhow!("{op} error{details}"));
    }
    ensure!(
        bytes.len() <= 65536 && json.is_object(),
        "invalid {op} response"
    );
    let c = &json["Result"]["Credentials"];
    let field = |k: &str| c[k].as_str().unwrap_or("").to_owned();
    let expiry = field(if oidc { "Expiration" } else { "ExpiredTime" })
        .parse::<DateTime<Utc>>()
        .ok();
    let key = Key {
        id: field("AccessKeyId"),
        secret: field("SecretAccessKey"),
        token: field("SessionToken"),
        expiry,
    };
    ensure!(
        key.expiry.is_some() && key.valid() && !key.token.is_empty(),
        "Volcengine STS returned invalid or expired credentials"
    );
    Ok(key)
}

pub(super) fn details(code: &serde_json::Value, id: &serde_json::Value) -> String {
    let mut s = String::new();
    for (k, v) in [("code", code), ("request-id", id)] {
        if let Some(v) = v.as_str().filter(|v| {
            !v.is_empty()
                && v.len() <= 128
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        }) {
            s.push_str(&format!(" {k}={v}"));
        }
    }
    s
}

// Each waiter gets its own error while retaining the HTTP/IO retry classification.
fn refresh_error(err: &anyhow::Error) -> anyhow::Error {
    if let Some(status) = err.downcast_ref::<StatusError>() {
        return status.clone().into();
    }
    if let Some(io) = err.downcast_ref::<std::io::Error>() {
        return std::io::Error::new(io.kind(), io.to_string()).into();
    }
    anyhow!("{err}")
}

type Fetch = dyn Fn(&Context) -> Result<Key> + Send + Sync;
struct State {
    key: Key,
    fetched: Instant,
    next: Instant,
    active: bool,
    error: Option<anyhow::Error>,
}
pub(super) struct Credentials {
    state: Mutex<State>,
    changed: Condvar,
    stop: Context,
    fetch: Option<Box<Fetch>>,
}
impl Credentials {
    pub fn new(source: Source) -> Arc<Self> {
        if source.oidc.is_none() && source.role.is_empty() {
            Self::cache(source.base, None)
        } else {
            Self::cache(Key::default(), Some(Box::new(move |ctx| source.fetch(ctx))))
        }
    }
    pub fn cache(key: Key, fetch: Option<Box<Fetch>>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                key,
                fetched: Instant::now(),
                next: Instant::now(),
                active: false,
                error: None,
            }),
            changed: Condvar::new(),
            stop: Context::default(),
            fetch,
        })
    }
    pub fn resolve(self: &Arc<Self>, ctx: &Context, ttl: Option<Duration>) -> Result<Key> {
        let mut s = self.state.lock().unwrap();
        let mut waited = false;
        loop {
            ctx.check()?;
            self.stop.check()?;
            let valid = s.key.valid();
            if waited && !s.active {
                if let Some(err) = &s.error {
                    return Err(refresh_error(err));
                }
                ensure!(valid, "TOS credential expired before signing");
                return Ok(s.key.clone());
            }
            let blocked = s.error.is_some() && Instant::now() < s.next;
            if !valid && blocked {
                return Err(refresh_error(s.error.as_ref().unwrap()));
            }
            let force = !blocked
                && s.fetched.elapsed() >= Duration::from_secs(300)
                && ttl.zip(s.key.expiry).is_some_and(|(ttl, end)| {
                    (end - Utc::now()).to_std().unwrap_or_default() < ttl
                });
            if self.fetch.is_some() && !s.active && (!valid || force || Instant::now() >= s.next) {
                s.active = true;
                let owner = self.clone();
                std::thread::spawn(move || owner.refresh());
            }
            if valid && !force {
                return Ok(s.key.clone());
            }
            ensure!(s.active, "TOS credential expired before signing");
            waited = true;
            s = self
                .changed
                .wait_timeout(s, Duration::from_millis(10))
                .unwrap()
                .0;
        }
    }
    #[cfg(test)]
    pub fn age(&self, seconds: u64) {
        self.state.lock().unwrap().fetched = Instant::now() - Duration::from_secs(seconds);
    }
    fn refresh(&self) {
        let ctx = self.stop.child();
        let timer = deadline(&ctx, 10);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            (self.fetch.as_ref().unwrap())(&ctx)
        }))
        .unwrap_or_else(|_| Err(anyhow!("TOS credential refresh panicked")));
        timer.abort();
        let mut s = self.state.lock().unwrap();
        let now = Instant::now();
        match result {
            Ok(key) => {
                let lifetime = key
                    .expiry
                    .and_then(|d| (d - Utc::now()).to_std().ok())
                    .unwrap_or_default();
                s.next = now + lifetime - (lifetime / 10).min(Duration::from_secs(360));
                s.fetched = now;
                s.key = key;
                s.error = None;
            }
            Err(e) => {
                s.next = now + Duration::from_secs(30);
                s.error = Some(e);
            }
        }
        s.active = false;
        self.changed.notify_all();
    }
    pub fn close(&self) {
        self.stop.cancel();
        let mut s = self.state.lock().unwrap();
        while s.active {
            s = self.changed.wait(s).unwrap();
        }
    }
}
