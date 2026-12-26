// Copyright 2026 AsterSQL.
use super::credential::Key;
use anyhow::{Result, anyhow, ensure};
use hmac::{Hmac, Mac};
use reqwest::{Request, Response};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{self, Read},
    sync::{LazyLock, Mutex},
    time::Duration,
};
use storeapi::Context;

pub trait Transport: Send + Sync {
    fn send(&self, ctx: &Context, req: Request) -> Result<Response>;
    fn close(&self) {}
}

// Run HTTP on a separate runtime, including when called inside an executor task.
static HTTP: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
});
fn wait<T: Send + 'static>(
    ctx: &Context,
    f: impl Future<Output = reqwest::Result<T>> + Send + 'static,
) -> io::Result<T> {
    ctx.check()?;
    let ctx = ctx.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    HTTP.spawn(async move {
        let result = tokio::select! {
            _ = ctx.wait_cancelled() => Err(io::Error::other("context canceled")),
            result = f => result.map_err(|e| {
                let kind = if e.is_timeout() {
                    io::ErrorKind::TimedOut
                } else if e.is_builder() {
                    io::ErrorKind::InvalidInput
                } else {
                    io::ErrorKind::ConnectionAborted
                };
                io::Error::new(kind, "request failed")
            }),
        };
        let _ = tx.send(result);
    });
    rx.recv()
        .map_err(|_| io::Error::other("HTTP worker stopped"))?
}

pub(super) struct Http(Mutex<Option<reqwest::Client>>);
impl Http {
    pub fn new(opts: crate::storage::HttpTransport) -> Result<Self> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(60))
            .pool_max_idle_per_host(if opts.disable_keep_alives {
                0
            } else {
                opts.max_idle_connections_per_host
            })
            .build()
            .map_err(|_| anyhow!("failed to initialize TOS client"))?;
        Ok(Self(Mutex::new(Some(client))))
    }
}
impl Transport for Http {
    fn send(&self, ctx: &Context, req: Request) -> Result<Response> {
        let client = self
            .0
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow!("TOS client closed"))?;
        Ok(wait(ctx, async move { client.execute(req).await })?)
    }
    fn close(&self) {
        self.0.lock().unwrap().take();
    }
}

pub(super) struct Body(Context, Option<Response>, bytes::Bytes);
impl Body {
    pub fn new(ctx: &Context, r: Response) -> Self {
        Self(ctx.clone(), Some(r), bytes::Bytes::new())
    }
}
impl Read for Body {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        while self.2.is_empty() {
            let Some(mut r) = self.1.take() else {
                return Ok(0);
            };
            let (r, chunk) = wait(&self.0, async move {
                let c = r.chunk().await?;
                Ok((r, c))
            })?;
            let Some(chunk) = chunk else { return Ok(0) };
            self.1 = Some(r);
            self.2 = chunk;
        }
        let n = out.len().min(self.2.len());
        out[..n].copy_from_slice(&self.2.split_to(n));
        Ok(n)
    }
}
impl s3like::ReadCloser for Body {
    fn close(&mut self) -> io::Result<()> {
        self.1 = None;
        self.2 = bytes::Bytes::new();
        Ok(())
    }
}

#[derive(Clone, Debug, thiserror::Error)]
#[error("{operation} failed with HTTP {status}{details}")]
pub struct StatusError {
    pub operation: &'static str,
    pub status: u16,
    pub details: String,
}
impl StatusError {
    pub fn retryable(&self) -> bool {
        matches!(self.status, 408 | 429 | 500..=599)
    }
}
pub(super) fn send(
    http: &dyn Transport,
    ctx: &Context,
    req: Request,
    op: &'static str,
) -> Result<Response> {
    ctx.check()?;
    let result = http.send(ctx, req);
    ctx.check()?;
    result.map_err(|e| {
        let kind = e
            .downcast_ref::<io::Error>()
            .map_or(io::ErrorKind::Other, io::Error::kind);
        io::Error::new(kind, format!("{op} request failed")).into()
    })
}

pub(super) type Fields = BTreeMap<String, String>;
pub(super) fn encode(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char)
        } else {
            write!(out, "%{b:02X}").unwrap()
        }
    }
    out
}
fn query(fields: &Fields) -> String {
    fields
        .iter()
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}
fn mac(key: &[u8], value: &str) -> Vec<u8> {
    let mut h = Hmac::<Sha256>::new_from_slice(key).unwrap();
    h.update(value.as_bytes());
    h.finalize().into_bytes().to_vec()
}

pub(super) struct Operation {
    pub method: &'static str,
    pub url: url::Url,
    pub params: Fields,
    pub headers: Fields,
    pub data: Vec<u8>,
}
impl Operation {
    pub fn new(method: &'static str, url: url::Url) -> Self {
        Self {
            method,
            url,
            params: Fields::new(),
            headers: Fields::new(),
            data: vec![],
        }
    }
    pub fn sign(
        mut self,
        key: &Key,
        region: &str,
        sts: bool,
        ttl: Option<Duration>,
    ) -> Result<Request> {
        ensure!(key.valid(), "TOS credential expired before signing");
        let now = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        let date = &now[..8];
        let (service, algorithm, prefix) = if sts {
            ("sts", "HMAC-SHA256", "x-")
        } else {
            ("tos", "TOS4-HMAC-SHA256", "x-tos-")
        };
        let scope = format!("{date}/{region}/{service}/request");
        let credential = format!("{}/{scope}", key.id);
        let hash = if sts {
            format!("{:x}", Sha256::digest(&self.data))
        } else {
            "UNSIGNED-PAYLOAD".into()
        };
        let host = &self.url[url::Position::BeforeHost..url::Position::AfterPort];
        self.headers.insert("host".into(), host.to_owned());
        if let Some(ttl) = ttl {
            for (k, v) in [
                ("Algorithm", algorithm.into()),
                ("Credential", credential.clone()),
                ("Date", now.clone()),
                ("Expires", ttl.as_secs().max(1).to_string()),
                ("SignedHeaders", "host".into()),
            ] {
                self.params.insert(format!("X-Tos-{k}"), v);
            }
            if !key.token.is_empty() {
                self.params
                    .insert("X-Tos-Security-Token".into(), key.token.clone());
            }
        } else {
            self.headers.insert(format!("{prefix}date"), now.clone());
            self.headers
                .insert(format!("{prefix}content-sha256"), hash.clone());
            if !key.token.is_empty() {
                self.headers
                    .insert(format!("{prefix}security-token"), key.token.clone());
            }
        }
        let signed: Vec<_> = self
            .headers
            .iter()
            .filter(|(k, _)| k.starts_with(prefix) || matches!(k.as_str(), "host" | "content-type"))
            .collect();
        let names = signed
            .iter()
            .map(|(k, _)| k.as_str())
            .collect::<Vec<_>>()
            .join(";");
        let headers = signed
            .iter()
            .map(|(k, v)| format!("{k}:{}\n", v.trim()))
            .collect::<String>();
        let canonical = format!(
            "{}\n{}\n{}\n{headers}\n{names}\n{hash}",
            self.method,
            self.url.path(),
            query(&self.params)
        );
        let to_sign = format!(
            "{algorithm}\n{now}\n{scope}\n{:x}",
            Sha256::digest(canonical.as_bytes())
        );
        let mut derived = key.secret.as_bytes().to_vec();
        for value in [date, region, service, "request"] {
            derived = mac(&derived, value)
        }
        let signature = mac(&derived, &to_sign)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        if ttl.is_some() {
            self.params.insert("X-Tos-Signature".into(), signature);
        } else {
            let sep = if sts { ", " } else { "," };
            let auth = format!(
                "{algorithm} Credential={credential}{sep}SignedHeaders={names}{sep}Signature={signature}"
            );
            self.headers.insert("authorization".into(), auth);
        }
        if !self.params.is_empty() {
            self.url.set_query(Some(&query(&self.params)))
        }
        let mut req = Request::new(self.method.parse()?, self.url);
        for (k, v) in self.headers {
            req.headers_mut().insert(
                http::HeaderName::from_bytes(k.as_bytes())?,
                v.parse().map_err(|_| anyhow!("invalid request header"))?,
            );
        }
        if matches!(self.method, "POST" | "PUT") {
            req.headers_mut()
                .insert(http::header::CONTENT_LENGTH, self.data.len().into());
            *req.body_mut() = Some(self.data.into());
        }
        Ok(req)
    }
}
pub(super) fn deadline(ctx: &Context, seconds: u64) -> tokio::task::JoinHandle<()> {
    let ctx = ctx.clone();
    HTTP.spawn(async move {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        ctx.cancel()
    })
}
