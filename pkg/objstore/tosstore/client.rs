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
    credential::{Credentials, details},
    multipart::Upload,
    transport::*,
};
use crate::parse::S3;
use anyhow::{Result, anyhow, bail, ensure};
use base64::Engine;
use md5::{Digest, Md5};
use objectio::recording::AccessStats;
use reqwest::Response;
use s3like::{CopyInput, GetResp, HeadObjectResp, ListResp, Object, PrefixClient, Uploader};
use serde_json::{Value, json};
use std::{io::Read, sync::Arc, time::Duration};
use storeapi::Context;

#[derive(Clone)]
pub(super) struct Client {
    pub http: Arc<dyn Transport>,
    pub creds: Arc<Credentials>,
    pub config: Arc<S3>,
    pub loc: storeapi::BucketPrefix,
    pub endpoint: url::Url,
    pub public: url::Url,
    pub stats: Option<Arc<AccessStats>>,
}
#[derive(Debug, thiserror::Error)]
#[error("TOS object does not exist")]
struct MissingKey;

pub(super) fn header(r: &Response, k: &str) -> Option<String> {
    r.headers().get(k)?.to_str().ok().map(str::to_owned)
}
pub(super) fn response_json(ctx: &Context, r: Response, op: &str) -> Result<Value> {
    let mut buf = vec![];
    Body::new(ctx, r)
        .read_to_end(&mut buf)
        .map_err(|e| std::io::Error::new(e.kind(), format!("{op} request failed")))?;
    serde_json::from_slice(&buf)
        .map_err(|_| anyhow!("{op} returned invalid or incomplete response"))
}
pub(super) fn path(key: &str) -> String {
    key.split('/').map(encode).collect::<Vec<_>>().join("/")
}
impl Client {
    pub fn operation(
        &self,
        method: &'static str,
        name: Option<&str>,
        public: bool,
    ) -> Result<Operation> {
        let mut url = if public {
            self.public.clone()
        } else {
            self.endpoint.clone()
        };
        let mut target = String::new();
        if url.host_str().unwrap().parse::<std::net::IpAddr>().is_ok()
            || matches!(url.host(), Some(url::Host::Ipv6(_)))
        {
            target = format!("/{}", self.loc.Bucket);
        } else {
            let host = format!("{}.{}", self.loc.Bucket, url.host_str().unwrap());
            url.set_host(Some(&host))
                .map_err(|_| anyhow!("invalid TOS bucket"))?;
        }
        if let Some(name) = name {
            target.push('/');
            target.push_str(&path(&self.loc.ObjectKey(name)));
        }
        url.set_path(&target);
        ensure!(
            target.is_empty() || url.path() == target,
            "invalid TOS object path"
        );
        Ok(Operation::new(method, url))
    }
    pub fn write_request(&self, method: &'static str, name: &str) -> Result<Operation> {
        let mut op = self.operation(method, Some(name), false)?;
        let q = &self.config;
        for (k, v) in [
            ("acl", &q.acl),
            ("storage-class", &q.storage_class),
            ("server-side-encryption", &q.sse),
            ("server-side-encryption-kms-key-id", &q.sse_kms_key_id),
        ] {
            if !v.is_empty() {
                op.headers.insert(format!("x-tos-{k}"), v.clone());
            }
        }
        Ok(op)
    }
    pub fn request(&self, ctx: &Context, op: &'static str, mut req: Operation) -> Result<Response> {
        let key = self.creds.resolve(ctx, None)?;
        if matches!(op, "HeadObject" | "ListObjects" | "PutObject") {
            s3like::RecordAPICall(
                s3like::BackendTOS,
                if op == "HeadObject" {
                    s3like::APICallHeadObjects
                } else {
                    op
                },
            );
        }
        if matches!(op, "DeleteMultiObjects" | "CompleteMultipartUpload") {
            req.headers.insert(
                "content-md5".into(),
                base64::engine::general_purpose::STANDARD.encode(Md5::digest(&req.data)),
            );
        }
        let req = req.sign(&key, &self.config.region, false, None)?;
        let mut record = http::Request::new(());
        *record.method_mut() = req.method().clone();
        AccessStats::rec_request(self.stats.as_deref(), Some(&record));
        let r = send(self.http.as_ref(), ctx, req, op)?;
        if r.status().is_success() {
            return Ok(r);
        }
        let status = r.status().as_u16();
        let ec = header(&r, "x-tos-ec");
        let id = header(&r, "x-tos-request-id");
        let mut buf = vec![];
        let _ = Body::new(ctx, r).take(65536).read_to_end(&mut buf);
        ctx.check()?;
        let err = serde_json::from_slice::<Value>(&buf).unwrap_or_default();
        if matches!(op, "GetObject" | "HeadObject" | "HeadBucket") {
            if ec.as_deref() == Some("0006-00000001")
                || err["EC"] == "0006-00000001"
                || err["Code"] == "NoSuchBucket"
                || (op == "HeadBucket" && status == 404)
            {
                bail!(s3like::ErrNoSuchBucket)
            }
            if op != "HeadBucket" && (status == 404 || err["Code"] == "NoSuchKey") {
                return Err(MissingKey.into());
            }
        }
        let id = id
            .map(Value::String)
            .unwrap_or_else(|| err["RequestId"].clone());
        Err(StatusError {
            operation: op,
            status,
            details: details(&err["Code"], &id),
        }
        .into())
    }
}
impl PrefixClient for Client {
    fn CheckBucketExistence(&self, ctx: &Context) -> Result<()> {
        self.request(ctx, "HeadBucket", self.operation("HEAD", None, false)?)?;
        Ok(())
    }
    fn CheckListObjects(&self, ctx: &Context) -> Result<()> {
        self.ListObjects(ctx, "", "", None, 1)?;
        Ok(())
    }
    fn CheckGetObject(&self, ctx: &Context) -> Result<()> {
        match self.GetObject(ctx, &storeapi::GenPermCheckObjectKey(), 0, 0) {
            Err(e) if e.is::<MissingKey>() => Ok(()),
            result => {
                if let Some(mut r) = result? {
                    r.Body.close()?
                }
                Ok(())
            }
        }
    }
    fn CheckPutAndDeleteObject(&self, ctx: &Context) -> Result<()> {
        let key = storeapi::GenPermCheckObjectKey();
        self.PutObject(ctx, &key, b"check")
            .and(self.DeleteObject(ctx, &key))
    }
    fn GetObject(
        &self,
        ctx: &Context,
        name: &str,
        start: i64,
        end: i64,
    ) -> Result<Option<GetResp>> {
        let mut req = self.operation("GET", Some(name), false)?;
        let (full, range) = storeapi::GetHTTPRange(start, end);
        if !full {
            req.headers.insert("range".into(), range);
        }
        let r = self.request(ctx, "GetObject", req)?;
        Ok(Some(GetResp {
            ContentLength: header(&r, "content-length").and_then(|s| s.parse().ok()),
            ContentRange: header(&r, "content-range"),
            IsFullRange: full,
            Body: Box::new(Body::new(ctx, r)),
        }))
    }
    fn PutObject(&self, ctx: &Context, name: &str, data: &[u8]) -> Result<()> {
        let mut req = self.write_request("PUT", name)?;
        req.data = data.to_vec();
        self.request(ctx, "PutObject", req)?;
        Ok(())
    }
    fn DeleteObject(&self, ctx: &Context, name: &str) -> Result<()> {
        self.request(
            ctx,
            "DeleteObject",
            self.operation("DELETE", Some(name), false)?,
        )?;
        Ok(())
    }
    fn DeleteObjects(&self, ctx: &Context, names: &[String]) -> Result<()> {
        if names.is_empty() {
            return Ok(());
        }
        let mut req = self.operation("POST", None, false)?;
        req.params.insert("delete".into(), String::new());
        let keys = names
            .iter()
            .map(|n| json!({"Key":self.loc.ObjectKey(n)}))
            .collect::<Vec<_>>();
        req.data = serde_json::to_vec(&json!({"Objects":keys}))?;
        let out = response_json(
            ctx,
            self.request(ctx, "DeleteMultiObjects", req)?,
            "DeleteMultiObjects",
        )?;
        if let Some(errors) = out["Error"].as_array().filter(|a| !a.is_empty()) {
            let mut codes = vec![];
            for e in errors {
                if let Some(code) = e["Code"]
                    .as_str()
                    .filter(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_alphanumeric()))
                {
                    if !codes.contains(&code) {
                        codes.push(code)
                    }
                }
            }
            let extra = if codes.is_empty() {
                String::new()
            } else {
                format!(" (codes={})", codes.join(","))
            };
            bail!(
                "DeleteMultiObjects returned {} deletion errors{extra}",
                errors.len()
            )
        }
        Ok(())
    }
    fn HeadObject(&self, ctx: &Context, name: &str) -> Result<Option<HeadObjectResp>> {
        let r = self.request(
            ctx,
            "HeadObject",
            self.operation("HEAD", Some(name), false)?,
        )?;
        Ok(Some(HeadObjectResp {
            ReplicationStatus: header(&r, "x-tos-replication-status").unwrap_or_default(),
        }))
    }
    fn IsObjectExists(&self, ctx: &Context, name: &str) -> Result<bool> {
        match self.HeadObject(ctx, name) {
            Ok(_) => Ok(true),
            Err(e) if e.is::<MissingKey>() => Ok(false),
            Err(e) => Err(e),
        }
    }
    fn ListObjects(
        &self,
        ctx: &Context,
        prefix: &str,
        start: &str,
        token: Option<&str>,
        max: isize,
    ) -> Result<Option<ListResp>> {
        let mut req = self.operation("GET", None, false)?;
        req.params.insert("list-type".into(), "2".into());
        req.params
            .insert("prefix".into(), self.loc.ObjectKey(prefix));
        req.params.insert("max-keys".into(), max.to_string());
        if !start.is_empty() {
            req.params
                .insert("start-after".into(), self.loc.ObjectKey(start));
        }
        if let Some(t) = token {
            req.params.insert("continuation-token".into(), t.into());
        }
        let v = response_json(ctx, self.request(ctx, "ListObjects", req)?, "ListObjects")?;
        #[derive(serde::Deserialize)]
        struct Entry {
            Key: String,
            Size: i64,
        }
        #[derive(serde::Deserialize, Default)]
        #[serde(default)]
        struct Page {
            IsTruncated: bool,
            NextContinuationToken: String,
            Contents: Option<Vec<Entry>>,
        }
        let page: Page = serde_json::from_value(v)
            .map_err(|_| anyhow!("ListObjects returned invalid or incomplete response"))?;
        let next = page.NextContinuationToken;
        ensure!(
            !page.IsTruncated || (!next.is_empty() && Some(next.as_str()) != token),
            "TOS ListObjects truncated response did not advance continuation token"
        );
        Ok(Some(ListResp {
            IsTruncated: page.IsTruncated,
            NextContinuationToken: (!next.is_empty()).then_some(next),
            Objects: page
                .Contents
                .unwrap_or_default()
                .into_iter()
                .map(|e| Object {
                    Key: e.Key,
                    Size: e.Size,
                })
                .collect(),
        }))
    }
    fn CopyObject(&self, ctx: &Context, input: &CopyInput) -> Result<()> {
        let mut req = self.write_request("PUT", &input.ToKey)?;
        req.headers.insert(
            "x-tos-copy-source".into(),
            format!(
                "/{}/{}",
                input.FromLoc.Bucket,
                encode(&input.FromLoc.ObjectKey(&input.FromKey))
            ),
        );
        let out = response_json(ctx, self.request(ctx, "CopyObject", req)?, "CopyObject")?;
        ensure!(
            out["ETag"].as_str().is_some_and(|s| !s.is_empty()),
            "CopyObject returned invalid or incomplete response"
        );
        Ok(())
    }
    fn PresignObject(&self, ctx: &Context, name: &str, ttl: Duration) -> Result<String> {
        ensure!(
            !ttl.is_zero() && ttl <= Duration::from_secs(604800),
            "TOS presign expiry must be positive and at most seven days"
        );
        let key = self.creds.resolve(ctx, Some(ttl))?;
        let req = self.operation("GET", Some(name), true)?.sign(
            &key,
            &self.config.region,
            false,
            Some(ttl),
        )?;
        Ok(req.url().to_string())
    }
    fn MultipartWriter(
        &self,
        _: &Context,
        name: &str,
    ) -> Result<Option<Box<dyn objectio::Writer>>> {
        Ok(Some(Box::new(Upload::new(self, name, 0, 1))))
    }
    fn MultipartUploader(&self, name: &str, size: i64, workers: i32) -> Option<Box<dyn Uploader>> {
        Some(Box::new(Upload::new(self, name, size, workers)))
    }
}
