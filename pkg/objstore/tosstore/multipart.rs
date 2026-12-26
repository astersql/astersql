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
    client::{Client, header, response_json},
    transport::deadline,
};
use crate::storage::{self, ObjectWriter};
use anyhow::{Result, anyhow, ensure};
use s3like::{PrefixClient, Uploader};
use serde_json::json;
use std::{
    io::{self, Read},
    sync::{Arc, Mutex},
    thread::JoinHandle,
};
use storeapi::Context;

// Retain the first substantive failure even when a sibling subsequently
// observes cancellation. Limit outstanding part bodies to the worker count.
pub(super) struct Upload {
    client: Client,
    name: String,
    size: usize,
    workers: usize,
    id: String,
    parts: Vec<(usize, String)>,
    pending: Vec<JoinHandle<Option<(usize, String)>>>,
    failure: Arc<Mutex<Option<String>>>,
    child: Option<Context>,
    done: bool,
    buffer: Vec<u8>,
}
impl Upload {
    pub fn new(client: &Client, name: &str, size: i64, workers: i32) -> Self {
        Self {
            client: client.clone(),
            name: name.into(),
            size: if size > 0 {
                size as usize
            } else {
                unsafe { s3like::WriteBufferSize }
            },
            workers: workers.max(1) as usize,
            id: String::new(),
            parts: vec![],
            pending: vec![],
            failure: Default::default(),
            child: None,
            done: false,
            buffer: vec![],
        }
    }
    fn start(&mut self, ctx: &Context) -> Result<()> {
        let mut op = self.client.write_request("POST", &self.name)?;
        op.params.insert("uploads".into(), String::new());
        let v = response_json(
            ctx,
            self.client.request(ctx, "CreateMultipartUpload", op)?,
            "CreateMultipartUpload",
        )?;
        self.id = v["UploadId"].as_str().unwrap_or_default().into();
        ensure!(
            !self.id.is_empty(),
            "TOS returned an empty multipart upload ID"
        );
        self.child = Some(ctx.child());
        Ok(())
    }
    fn check(&self, ctx: &Context) -> Result<()> {
        if let Some(e) = self.failure.lock().unwrap().as_ref() {
            return Err(anyhow!("{e}"));
        }
        ensure!(!self.done, "TOS writer closed");
        ctx.check()?;
        Ok(())
    }
    fn join_one(&mut self) -> Result<()> {
        let idx = self
            .pending
            .iter()
            .position(|p| p.is_finished())
            .unwrap_or(0);
        if let Some(part) = self
            .pending
            .swap_remove(idx)
            .join()
            .map_err(|_| anyhow!("TOS upload worker panicked"))?
        {
            self.parts.push(part)
        }
        Ok(())
    }
    pub(super) fn next_number(count: usize) -> Result<usize> {
        ensure!(
            count < storeapi::MaxUploadParts,
            storeapi::ErrExceedMaxUploadParts
        );
        Ok(count + 1)
    }
    fn part(&mut self, ctx: &Context, data: Vec<u8>) -> Result<()> {
        self.check(ctx)?;
        if data.is_empty() {
            return Ok(());
        }
        if self.id.is_empty() {
            self.start(ctx)?
        }
        if self.pending.len() >= self.workers {
            self.join_one()?;
            self.check(ctx)?;
        }
        let number = Self::next_number(self.pending.len() + self.parts.len())?;
        let mut op = self.client.operation("PUT", Some(&self.name), false)?;
        op.params.insert("partNumber".into(), number.to_string());
        op.params.insert("uploadId".into(), self.id.clone());
        op.data = data;
        let client = self.client.clone();
        let upload = self.child.as_ref().unwrap().clone();
        let failure = self.failure.clone();
        let job = move || match client.request(&upload, "UploadPart", op).and_then(|r| {
            header(&r, "etag")
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("missing TOS part ETag"))
        }) {
            Ok(tag) => Some((number, tag)),
            Err(e) => {
                failure.lock().unwrap().get_or_insert_with(|| e.to_string());
                upload.cancel();
                None
            }
        };
        if self.workers == 1 {
            if let Some(p) = job() {
                self.parts.push(p)
            }
            self.check(ctx)?;
        } else {
            self.pending.push(std::thread::spawn(job))
        }
        Ok(())
    }
    fn finish(&mut self, ctx: &Context) -> Result<()> {
        self.check(ctx)?;
        while !self.pending.is_empty() {
            self.join_one()?;
        }
        self.check(ctx)?;
        if self.id.is_empty() {
            self.client.PutObject(ctx, &self.name, &self.buffer)?;
        } else {
            self.parts.sort_unstable_by_key(|p| p.0);
            let parts = self
                .parts
                .iter()
                .map(|(n, tag)| json!({"PartNumber":n,"ETag":tag}))
                .collect::<Vec<_>>();
            let mut op = self.client.operation("POST", Some(&self.name), false)?;
            op.params.insert("uploadId".into(), self.id.clone());
            op.data = serde_json::to_vec(&json!({"Parts":parts}))?;
            let out = response_json(
                ctx,
                self.client.request(ctx, "CompleteMultipartUpload", op)?,
                "CompleteMultipartUpload",
            )?;
            ensure!(
                out["ETag"].as_str().is_some_and(|s| !s.is_empty()),
                "TOS CompleteMultipartUpload did not confirm completion"
            );
        }
        self.done = true;
        Ok(())
    }
    fn abort(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        if let Some(child) = &self.child {
            child.cancel()
        }
        while !self.pending.is_empty() {
            let _ = self.join_one();
        }
        if self.id.is_empty() {
            return;
        }
        let ctx = Context::default();
        let timer = deadline(&ctx, 5);
        if let Ok(mut op) = self.client.operation("DELETE", Some(&self.name), false) {
            op.params.insert("uploadId".into(), self.id.clone());
            let _ = self.client.request(&ctx, "AbortMultipartUpload", op);
        }
        timer.abort();
    }
    fn fail(&mut self, e: anyhow::Error) -> anyhow::Error {
        let mut failure = self.failure.lock().unwrap();
        let first = failure.get_or_insert_with(|| e.to_string()).clone();
        drop(failure);
        self.abort();
        if first == e.to_string() {
            e
        } else {
            anyhow!("{first}")
        }
    }
    fn feed(&mut self, ctx: &Context, mut data: &[u8]) -> Result<()> {
        self.check(ctx)?;
        while !data.is_empty() {
            if self.buffer.len() == self.size {
                let part = std::mem::take(&mut self.buffer);
                self.part(ctx, part)?;
            }
            let n = data.len().min(self.size - self.buffer.len());
            self.buffer.extend_from_slice(&data[..n]);
            data = &data[n..];
        }
        self.check(ctx)
    }
    fn flush(&mut self, ctx: &Context) -> Result<()> {
        if !self.id.is_empty() || self.workers == 1 {
            let last = std::mem::take(&mut self.buffer);
            self.part(ctx, last)?;
        }
        self.finish(ctx)
    }
}
impl Drop for Upload {
    fn drop(&mut self) {
        self.abort();
    }
}
impl objectio::Writer for Upload {
    fn write(&mut self, ctx: &Context, data: &[u8]) -> io::Result<usize> {
        self.part(ctx, data.to_vec())
            .map_err(|e| io::Error::other(self.fail(e)))?;
        Ok(data.len())
    }
    fn close(&mut self, ctx: &Context) -> io::Result<()> {
        self.finish(ctx).map_err(|e| io::Error::other(self.fail(e)))
    }
}
impl ObjectWriter for Upload {
    fn write(&mut self, ctx: &storage::Context, data: &[u8]) -> Result<usize> {
        self.feed(&ctx.io_context(), data)
            .map_err(|e| self.fail(e))?;
        objectio::recording::AccessStats::rec_write(self.client.stats.as_deref(), data.len());
        Ok(data.len())
    }
    fn close(&mut self, ctx: &storage::Context) -> Result<()> {
        self.flush(&ctx.io_context()).map_err(|e| self.fail(e))
    }
}
impl Uploader for Upload {
    fn Upload(&self, ctx: &Context, r: &mut dyn Read) -> Result<()> {
        let mut w = Self::new(
            &self.client,
            &self.name,
            self.size as i64,
            self.workers as i32,
        );
        let mut chunk = vec![0; self.size.min(64 * 1024)];
        loop {
            w.check(ctx)?;
            match r.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => w.feed(ctx, &chunk[..n])?,
                Err(e) => {
                    w.check(ctx)?;
                    return Err(w.fail(e.into()));
                }
            }
        }
        if w.id.is_empty() {
            w.finish(ctx)
        } else {
            w.flush(ctx)
        }
    }
}
