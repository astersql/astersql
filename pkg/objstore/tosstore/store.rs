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
    client::{Client, path},
    credential::{Credentials, Source},
    multipart::Upload,
    transport::{Http, Transport},
};
use crate::{parse::S3, storage::*};
use anyhow::{Result, ensure};
use s3like::invalid_storage_config as invalid;
use std::{
    any::Any,
    io::{self, Read, Seek},
    sync::{Arc, Once},
    time::Duration,
};
use url::Url;

pub(super) fn parse_endpoint(raw: &str) -> Result<Url> {
    let fail = || invalid("invalid TOS endpoint URL");
    let (_, authority) = raw.split_once("://").ok_or_else(fail)?;
    ensure!(
        !authority.trim_end_matches('/').is_empty()
            && !authority
                .strip_suffix('/')
                .unwrap_or(authority)
                .contains(['@', '/', '?', '#', '\\'])
            && !raw.chars().any(char::is_whitespace),
        fail()
    );
    let url = Url::parse(raw).map_err(|_| fail())?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.host().is_some() && url.path() == "/",
        fail()
    );
    Ok(url)
}

pub(super) fn endpoints(
    raw: &str,
    input: &str,
    volc: &str,
    fallback: &str,
) -> Result<(Url, Url, String)> {
    let mut region = input.trim().to_owned();
    let volc = volc.trim();
    let mut public = None;
    let data = if !raw.is_empty() {
        let u = parse_endpoint(raw)?;
        let host = u.host_str().unwrap().trim_end_matches('.');
        ensure!(
            !host.starts_with("tos-s3-") && !host.contains(".tos-s3-"),
            invalid("use a native TOS endpoint instead of a tos-s3 endpoint")
        );
        if let Some((derived, suffix)) = host.strip_prefix("tos-").and_then(|s| s.split_once('.'))
            && matches!(
                suffix,
                "volces.com" | "ivolces.com" | "volces.cn" | "ivolces.cn"
            )
            && derived
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            ensure!(
                region.is_empty() || region == derived,
                invalid("TOS endpoint and explicit region do not match")
            );
            region = derived.to_owned();
            if let Some(suffix) = suffix.strip_prefix('i') {
                let mut p = u.clone();
                p.set_host(Some(&format!("tos-{region}.{suffix}")))
                    .map_err(|_| invalid("invalid TOS endpoint URL"))?;
                public = Some(p);
            }
        }
        Some(u)
    } else {
        None
    };
    if region.is_empty() {
        region = if volc.is_empty() {
            fallback.trim()
        } else {
            volc
        }
        .to_owned()
    }
    ensure!(
        region.split('-').all(|part| !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())),
        invalid("a valid TOS region is required")
    );
    let data = match data {
        Some(u) => u,
        None => {
            let u = parse_endpoint(&format!("https://tos-{region}.volces.com"))?;
            if region == volc {
                public = Some(u);
                parse_endpoint(&format!("https://tos-{region}.ivolces.com"))?
            } else {
                u
            }
        }
    };
    Ok((data.clone(), public.unwrap_or(data), region))
}

pub struct TOSStore {
    inner: s3like::Storage,
    pub(super) client: Client,
    closed: Once,
}

pub fn NewTOSStorage(ctx: &Context, backend: &mut S3, opts: &Options) -> Result<TOSStore> {
    let mut q = backend.clone();
    ensure!(
        q.profile.is_empty(),
        invalid("volcengine TOS does not support profile")
    );
    ensure!(
        q.sse_kms_encryption_context.is_empty(),
        invalid("volcengine TOS does not support sse-kms-context")
    );
    ensure!(
        q.role_arn.is_empty() || !q.role_arn.trim().is_empty(),
        invalid("role-arn cannot be blank")
    );
    ensure!(
        q.external_id.is_empty() || !q.external_id.trim().is_empty(),
        invalid("external-id cannot be blank")
    );
    ensure!(
        q.role_arn.is_empty() || q.external_id.is_empty(),
        invalid("volcengine TOS role-arn does not support external-id")
    );
    ensure!(
        !q.bucket.is_empty()
            && q.bucket
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-.".contains(&b)),
        invalid("invalid TOS bucket")
    );
    let (endpoint, public, region) = endpoints(
        &q.endpoint,
        &q.region,
        &std::env::var("VOLCENGINE_REGION").unwrap_or_default(),
        &std::env::var("REGION").unwrap_or_default(),
    )?;
    q.region = region;
    q.provider = s3like::TOSProvider.into();
    ctx.check_cancelled()?;
    let http: Arc<dyn Transport> = match &opts.tos_transport {
        Some(t) => t.clone(),
        None => Arc::new(Http::new(opts.http_client.unwrap_or_default().transport)?),
    };
    let creds = Credentials::new(Source::new(&q, http.clone())?);
    // The client obtains signing material only from the refreshable cache.
    q.access_key.clear();
    q.secret_access_key.clear();
    q.session_token.clear();
    let loc = storeapi::NewBucketPrefix(&q.bucket, &q.prefix);
    q.prefix = loc.PrefixStr();
    let config = s3like::backuppb::S3 {
        Bucket: q.bucket.clone(),
        Prefix: q.prefix.clone(),
        Provider: q.provider.clone(),
        Region: q.region.clone(),
        Endpoint: q.endpoint.clone(),
        Sse: q.sse.clone(),
        SseKmsKeyId: q.sse_kms_key_id.clone(),
        Acl: q.acl.clone(),
        StorageClass: q.storage_class.clone(),
        ..Default::default()
    };
    let stats = opts.access_recording.clone();
    let client = Client {
        creds,
        http,
        endpoint,
        public,
        loc: loc.clone(),
        config: Arc::new(q),
        stats: stats.clone(),
    };
    let inner = s3like::NewStorage(client.clone(), loc, config, stats);
    let store = TOSStore {
        inner,
        client,
        closed: Once::new(),
    };
    let io = ctx.io_context();
    store.client.creds.resolve(&io, None)?;
    let permissions = opts
        .check_permissions
        .iter()
        .map(|p| match p {
            Permission::AccessBuckets => storeapi::Permission::AccessBuckets,
            Permission::GetObject => storeapi::Permission::GetObject,
            Permission::ListObjects => storeapi::Permission::ListObjects,
            Permission::PutAndDeleteObject => storeapi::Permission::PutAndDeleteObject,
        })
        .collect::<Vec<_>>();
    if let Err(e) = s3like::CheckPermissions(&io, &store.client, &permissions) {
        ctx.check_cancelled()?;
        return Err(
            anyhow::Error::new(berrors::ErrStorageInvalidPermission.clone()).context(e.to_string()),
        );
    }
    let forwarded = if opts.send_credentials {
        let key = store.client.creds.resolve(&io, None)?;
        backend.role_arn.clear();
        if backend.region.is_empty() {
            backend.region = store.client.config.region.clone();
        }
        key
    } else {
        Default::default()
    };
    backend.access_key = forwarded.id;
    backend.secret_access_key = forwarded.secret;
    backend.session_token = forwarded.token;
    Ok(store)
}

struct Reader(Box<dyn objectio::Reader>);
impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}
impl Seek for Reader {
    fn seek(&mut self, p: io::SeekFrom) -> io::Result<u64> {
        self.0.seek(p)
    }
}
impl ObjectReader for Reader {
    fn close(&mut self) -> Result<()> {
        Ok(self.0.close()?)
    }
    fn get_file_size(&self) -> Result<i64> {
        Ok(self.0.file_size()?)
    }
}
impl Drop for TOSStore {
    fn drop(&mut self) {
        self.Close()
    }
}
impl Storage for TOSStore {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn URI(&self) -> String {
        format!(
            "tos://{}/{}",
            self.client.loc.Bucket,
            path(&self.client.loc.PrefixStr())
        )
    }
    fn DeleteFile(&self, c: &Context, n: &str) -> Result<()> {
        self.inner.DeleteFile(&c.io_context(), n)
    }
    fn DeleteFiles(&self, c: &Context, n: &[String]) -> Result<()> {
        self.inner.DeleteFiles(&c.io_context(), n)
    }
    fn WriteFile(&self, c: &Context, n: &str, d: &[u8]) -> Result<()> {
        self.inner.WriteFile(&c.io_context(), n, d)
    }
    fn ReadFile(&self, c: &Context, n: &str) -> Result<Vec<u8>> {
        self.inner.ReadFile(&c.io_context(), n)
    }
    fn FileExists(&self, c: &Context, n: &str) -> Result<bool> {
        self.inner.FileExists(&c.io_context(), n)
    }
    fn Open(
        &self,
        c: &Context,
        n: &str,
        o: Option<&ReaderOption>,
    ) -> Result<Box<dyn ObjectReader>> {
        let opt = o.map(|o| storeapi::ReaderOption {
            StartOffset: o.start_offset,
            EndOffset: o.end_offset,
            PrefetchSize: 0,
        });
        Ok(Box::new(Reader(self.inner.Open(
            c.io_context(),
            n,
            opt.as_ref(),
        )?)))
    }
    fn WalkDir(
        &self,
        c: &Context,
        o: Option<&WalkOption>,
        cb: &mut dyn FnMut(&str, i64) -> Result<()>,
    ) -> Result<()> {
        let opt = o.map(|o| storeapi::WalkOption {
            SubDir: o.sub_dir.clone(),
            ObjPrefix: o.obj_prefix.clone(),
            StartAfter: o.start_after.clone(),
            SkipSubDir: o.skip_sub_dir,
            IncludeTombstone: o.include_tombstone,
            ..Default::default()
        });
        self.inner.WalkDir(&c.io_context(), opt.as_ref(), cb)
    }
    fn Create(
        &self,
        c: &Context,
        n: &str,
        o: Option<&WriterOption>,
    ) -> Result<Box<dyn ObjectWriter>> {
        c.check_cancelled()?;
        let o = o.cloned().unwrap_or_default();
        Ok(Box::new(Upload::new(
            &self.client,
            n,
            o.PartSize,
            o.Concurrency,
        )))
    }
    fn Rename(&self, c: &Context, a: &str, b: &str) -> Result<()> {
        self.inner.Rename(&c.io_context(), a, b)
    }
    fn PresignFile(&self, c: &Context, n: &str, d: Duration) -> Result<String> {
        self.inner.PresignFile(&c.io_context(), n, d)
    }
    fn Close(&self) {
        self.closed.call_once(|| {
            self.inner.Close();
            self.client.creds.close();
            self.client.http.close();
        })
    }
    fn CopyFrom(&self, c: &Context, src: StorageRef, spec: &CopySpec) -> Result<()> {
        let src = src
            .as_any()
            .downcast_ref::<Self>()
            .ok_or_else(|| invalid("CopyFrom on TOS only supports TOS source storage"))?;
        self.inner.CopyFrom(
            &c.io_context(),
            &src.inner,
            &storeapi::CopySpec {
                From: spec.from.clone(),
                To: spec.to.clone(),
            },
        )
    }
}
