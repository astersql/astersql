// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::ffi::OsString;
use std::future::Future;
use std::io::{self, BufReader, Read};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use bytes::{Buf, Bytes};
use h2::{RecvStream, client::SendRequest};
use http::{HeaderMap, Request, StatusCode};
use serde::Deserialize;
use tokio::net::UnixStream;
use tokio::runtime::{Builder, Handle};
use tokio::sync::{Mutex, oneshot};

use crate::{Result, errors_new, tcontext};

const STATUS_TRAILER: &str = "x-dumper-scan-status";
const ERROR_TRAILER: &str = "x-dumper-scan-error";

pub fn parse_socket_url(address: &str) -> Result<PathBuf> {
    let invalid = || {
        errors_new(
            "dump service URL requires unix:///absolute/path.sock without an authority, query, or fragment",
        )
    };
    let path = address.strip_prefix("unix://").ok_or_else(invalid)?;
    if !path.starts_with('/')
        || path.contains(['?', '#'])
        || path.bytes().any(|c| c.is_ascii_control())
    {
        return Err(invalid());
    }
    let path = unescape(path.as_bytes(), false)
        .map_err(|err| errors_new(format!("parse dump service URL: {err}")))?;
    if path == b"/" || path.contains(&0) {
        return Err(invalid());
    }
    Ok(PathBuf::from(OsString::from_vec(path)))
}

fn unescape(mut encoded: &[u8], form: bool) -> Result<Vec<u8>> {
    let mut decoded = Vec::with_capacity(encoded.len());
    while let Some((&byte, rest)) = encoded.split_first() {
        encoded = rest;
        match byte {
            b'%' => {
                let mut value = [0; 1];
                let digits = encoded
                    .get(..2)
                    .ok_or_else(|| errors_new("invalid URL escape"))?;
                hex::decode_to_slice(digits, &mut value)
                    .map_err(|_| errors_new("invalid URL escape"))?;
                decoded.push(value[0]);
                encoded = &encoded[2..];
            }
            b'+' if form => decoded.push(b' '),
            _ => decoded.push(byte),
        }
    }
    Ok(decoded)
}

/// Half-open interval of logical TiDB keys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Range {
    pub start: Vec<u8>,
    pub end: Vec<u8>,
}

#[derive(Deserialize)]
struct HexRange {
    #[serde(default)]
    start_key_hex: String,
    #[serde(default)]
    end_key_hex: String,
}

#[derive(Deserialize)]
struct ShardResponse {
    #[serde(default)]
    ranges: Option<Vec<HexRange>>,
}

fn decode_shards(range: &Range, encoded: Vec<HexRange>) -> Result<Vec<Range>> {
    if encoded.is_empty() {
        return Err(errors_new("dump service shards returned no ranges"));
    }
    let mut ranges: Vec<Range> = Vec::with_capacity(encoded.len());
    for (index, shard) in encoded.into_iter().enumerate() {
        let start = hex::decode(shard.start_key_hex).map_err(|err| {
            errors_new(format!(
                "decode dump service shard range {index} start key: {err}"
            ))
        })?;
        let end = hex::decode(shard.end_key_hex).map_err(|err| {
            errors_new(format!(
                "decode dump service shard range {index} end key: {err}"
            ))
        })?;
        let next = ranges.last().map_or(&range.start, |shard| &shard.end);
        if &start != next {
            return Err(errors_new(format!(
                "dump service shard range {index} starts at {} instead of {}",
                hex::encode(&start),
                hex::encode(next)
            )));
        }
        if start >= end {
            return Err(errors_new(format!(
                "dump service shard range {index} is empty or reversed"
            )));
        }
        if end > range.end {
            return Err(errors_new(format!(
                "dump service shard range {index} ends outside the requested range"
            )));
        }
        ranges.push(Range { start, end });
    }
    let end = &ranges.last().unwrap().end;
    if end != &range.end {
        return Err(errors_new(format!(
            "dump service shard ranges end at {} instead of {}",
            hex::encode(end),
            hex::encode(&range.end)
        )));
    }
    Ok(ranges)
}

struct Transport {
    socket: PathBuf,
    sender: Mutex<Option<SendRequest<Bytes>>>,
    handle: Handle,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Transport {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Transport {
    fn run<T: Send + 'static>(
        &self,
        context: &tcontext::Context,
        operation: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        if context.Done() {
            return Err(errors_new("context canceled"));
        }
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let context = context.clone();
        self.handle.spawn(async move {
            let result = tokio::select! {
                biased;
                _ = async {
                    while !context.Done() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                } => Err(errors_new("context canceled")),
                result = operation => result,
            };
            let _ = send.send(result);
        });
        receive
            .recv()
            .map_err(|_| errors_new("dump service transport stopped"))?
    }
}

#[derive(Clone)]
pub(crate) struct Client(Arc<Transport>);

impl Client {
    pub fn new(address: &str) -> Result<Self> {
        Self::connect_to(parse_socket_url(address)?)
    }

    fn connect_to(socket: PathBuf) -> Result<Self> {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| errors_new(format!("start dump service transport: {err}")))?;
        let (stop, stopped) = oneshot::channel();
        let handle = runtime.handle().clone();
        let thread = thread::Builder::new()
            .name("dumpling-dump-service".into())
            .spawn(move || {
                let _ = runtime.block_on(stopped);
            })
            .map_err(|err| errors_new(format!("start dump service transport: {err}")))?;
        Ok(Self(Arc::new(Transport {
            socket,
            sender: Mutex::new(None),
            handle,
            stop: Some(stop),
            thread: Some(thread),
        })))
    }

    fn request(
        &self,
        context: &tcontext::Context,
        endpoint: &'static str,
        range: &Range,
    ) -> Result<Body> {
        let request = Request::get(format!(
            "http://dump-service/{endpoint}?end_key_hex={}&start_key_hex={}",
            hex::encode(&range.end),
            hex::encode(&range.start)
        ))
        .body(())
        .map_err(|err| errors_new(err.to_string()))?;
        let transport = self.0.clone();
        let response = self
            .0
            .run(context, async move {
                let mut cached = transport.sender.lock().await;
                let sender = match cached.take() {
                    Some(sender) => match sender.ready().await {
                        Ok(sender) => sender,
                        Err(_) => open_connection(&transport.socket).await?,
                    },
                    None => open_connection(&transport.socket).await?,
                };
                let mut sender = sender;
                let (response, _) = sender
                    .send_request(request, true)
                    .map_err(|err| errors_new(err.to_string()))?;
                *cached = Some(sender);
                drop(cached);
                drop(transport);
                response.await.map_err(|err| errors_new(err.to_string()))
            })
            .map_err(|err| {
                errors_new(format!(
                    "request dump service {}: {err}",
                    if endpoint == "data" { "scan" } else { endpoint }
                ))
            })?;
        let status = response.status();
        let reader = Body {
            client: self.clone(),
            context: context.clone(),
            stream: Some(response.into_body()),
            data: Bytes::new(),
            trailers: None,
        };
        if status != StatusCode::OK {
            let endpoint = if endpoint == "data" { "scan" } else { endpoint };
            let mut detail = Vec::new();
            let _ = reader.take(64 << 10).read_to_end(&mut detail);
            return Err(errors_new(format!(
                "dump service {endpoint} returned {status}: {}",
                String::from_utf8_lossy(&detail).trim()
            )));
        }
        Ok(reader)
    }

    pub fn shards(&self, context: &tcontext::Context, range: &Range) -> Result<Vec<Range>> {
        let body = self.request(context, "shards", range)?;
        let decoded = serde_json::Deserializer::from_reader(BufReader::new(body))
            .into_iter::<ShardResponse>()
            .next()
            .ok_or_else(|| errors_new("decode dump service shards response: EOF"))?
            .map_err(|err| errors_new(format!("decode dump service shards response: {err}")))?;
        decode_shards(range, decoded.ranges.unwrap_or_default())
    }

    pub fn scan(&self, context: &tcontext::Context, range: &Range) -> Result<Scan> {
        Ok(Scan(Some(BufReader::with_capacity(
            256 * 1024,
            self.request(context, "data", range)?,
        ))))
    }
}

async fn open_connection(socket: &Path) -> Result<SendRequest<Bytes>> {
    let stream = UnixStream::connect(socket)
        .await
        .map_err(|err| errors_new(err.to_string()))?;
    let (sender, connection) = h2::client::handshake(stream)
        .await
        .map_err(|err| errors_new(err.to_string()))?;
    tokio::spawn(connection);
    Ok(sender)
}

struct Body {
    client: Client,
    context: tcontext::Context,
    stream: Option<RecvStream>,
    data: Bytes,
    trailers: Option<HeaderMap>,
}

impl Read for Body {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        while self.data.is_empty() {
            let Some(mut stream) = self.stream.take() else {
                return Ok(0);
            };
            let (stream, data, trailers) = self
                .client
                .0
                .run(&self.context, async move {
                    match stream.data().await {
                        Some(chunk) => {
                            let chunk = chunk.map_err(|err| errors_new(err.to_string()))?;
                            stream
                                .flow_control()
                                .release_capacity(chunk.len())
                                .map_err(|err| errors_new(err.to_string()))?;
                            Ok((Some(stream), chunk, None))
                        }
                        None => {
                            let trailers = stream
                                .trailers()
                                .await
                                .map_err(|err| errors_new(err.to_string()))?;
                            Ok((None, Bytes::new(), trailers))
                        }
                    }
                })
                .map_err(io::Error::other)?;
            self.stream = stream;
            self.data = data;
            self.trailers = trailers;
        }
        let len = output.len().min(self.data.len());
        self.data.copy_to_slice(&mut output[..len]);
        Ok(len)
    }
}

pub(crate) struct Scan(Option<BufReader<Body>>);

impl Scan {
    pub fn read_row(&mut self, key: &mut Vec<u8>, value: &mut Vec<u8>) -> Result<bool> {
        let Some(input) = self.0.as_mut() else {
            return Ok(false);
        };
        match read_kv_row(input, key, value) {
            Ok(true) => Ok(true),
            Ok(false) => {
                let input = self.0.take().unwrap();
                completion(input.get_ref().trailers.as_ref())?;
                Ok(false)
            }
            Err(err) => {
                self.close();
                Err(err)
            }
        }
    }

    pub fn close(&mut self) {
        self.0.take();
    }
}

fn completion(trailers: Option<&HeaderMap>) -> Result<()> {
    let header = |name| {
        trailers
            .and_then(|values| values.get(name))
            .map_or(&[][..], |v| v.as_bytes())
    };
    match header(STATUS_TRAILER) {
        b"complete" => Ok(()),
        b"" => Err(errors_new(
            "dump service scan ended without a completion trailer",
        )),
        b"failed" => {
            let detail = unescape(header(ERROR_TRAILER), true)
                .map_err(|err| errors_new(format!("decode dump service scan error: {err}")))?;
            let message = if detail.is_empty() {
                "dump service scan failed".into()
            } else {
                format!(
                    "dump service scan failed: {}",
                    String::from_utf8_lossy(&detail)
                )
            };
            Err(errors_new(message))
        }
        status => Err(errors_new(format!(
            "dump service scan ended with unknown status {:?}",
            String::from_utf8_lossy(status)
        ))),
    }
}

fn read_kv_row(input: &mut impl Read, key: &mut Vec<u8>, value: &mut Vec<u8>) -> Result<bool> {
    let mut sizes = [0; 8];
    let read = input
        .read(&mut sizes[..1])
        .map_err(|err| frame_error("key size", err))?;
    if read == 0 {
        return Ok(false);
    }
    input
        .read_exact(&mut sizes[1..4])
        .map_err(|err| frame_error("key size", err))?;
    input
        .read_exact(&mut sizes[4..])
        .map_err(|err| frame_error("value size", err))?;
    let key_size = u32::from_le_bytes(sizes[..4].try_into().unwrap());
    let value_size = u32::from_le_bytes(sizes[4..].try_into().unwrap());
    if key_size == 0 {
        return Err(errors_new("invalid kv row with empty key"));
    }
    for (buffer, size, part) in [(key, key_size, "key"), (value, value_size, "value")] {
        buffer.clear();
        let size = u64::from(size);
        let read = input
            .take(size)
            .read_to_end(buffer)
            .map_err(|err| frame_error(part, err))?;
        if read as u64 != size {
            return Err(frame_error(part, io::ErrorKind::UnexpectedEof.into()));
        }
    }
    Ok(true)
}

fn frame_error(part: &str, err: io::Error) -> crate::Error {
    let detail = if err.kind() == io::ErrorKind::UnexpectedEof {
        "unexpected EOF".into()
    } else {
        err.to_string()
    };
    errors_new(format!("read kv row {part}: {detail}"))
}

#[cfg(test)]
#[path = "dumpservice_client_test.rs"]
pub(crate) mod tests;
