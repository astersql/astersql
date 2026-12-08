// Copyright 2026 AsterSQL.
// Copyright 2020 PingCAP, Inc.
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

// `WithCompression` 读写一致性测试。
//
// 确认 Gzip 包装写入后底层存的是压缩字节，而包装层读回仍为明文。

use std::collections::VecDeque;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use objstore::azblob::MemoryStorage;
use objstore::compress::{
    WithCompression, intercept_decompress_reader, new_limited_intercept_reader,
};
use objstore::objectio::{CompressType, Context, compressedio::DecompressConfig};
use objstore::storeapi::Storage;

fn gzip_member(content: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(content).unwrap();
    encoder.finish().unwrap()
}

#[derive(Default)]
struct ReaderState {
    close_count: AtomicUsize,
}

struct CompressionTestReader {
    inner: Cursor<Vec<u8>>,
    state: Arc<ReaderState>,
    close_error: Option<(io::ErrorKind, String)>,
}

impl CompressionTestReader {
    fn new(data: Vec<u8>, state: Arc<ReaderState>) -> Self {
        Self {
            inner: Cursor::new(data),
            state,
            close_error: None,
        }
    }
}

impl Read for CompressionTestReader {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.inner.read(output)
    }
}

impl Seek for CompressionTestReader {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.inner.seek(position)
    }
}

impl objstore::objectio::Reader for CompressionTestReader {
    fn close(&mut self) -> io::Result<()> {
        self.state.close_count.fetch_add(1, Ordering::SeqCst);
        match &self.close_error {
            Some((kind, message)) => Err(io::Error::new(*kind, message.clone())),
            None => Ok(()),
        }
    }

    fn file_size(&self) -> io::Result<i64> {
        Ok(self.inner.get_ref().len() as i64)
    }
}

struct BlockingReader {
    context: Arc<Mutex<Option<Context>>>,
    started: Option<mpsc::SyncSender<()>>,
    state: Arc<ReaderState>,
}

impl Read for BlockingReader {
    fn read(&mut self, _output: &mut [u8]) -> io::Result<usize> {
        if let Some(started) = self.started.take() {
            let _ = started.send(());
        }
        loop {
            let context = self.context.lock().unwrap().clone();
            if context.as_ref().is_some_and(Context::is_cancelled) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "operation cancelled",
                ));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Seek for BlockingReader {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Ok(0)
    }
}

impl objstore::objectio::Reader for BlockingReader {
    fn close(&mut self) -> io::Result<()> {
        self.state.close_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn file_size(&self) -> io::Result<i64> {
        Ok(16)
    }
}

#[derive(Clone)]
struct CompressionTestStorage {
    readers: Arc<Mutex<VecDeque<Box<dyn objstore::objectio::Reader>>>>,
    contexts: Arc<Mutex<Vec<Context>>>,
    latest_context: Arc<Mutex<Option<Context>>>,
    open_errors: Arc<Mutex<VecDeque<String>>>,
}

impl CompressionTestStorage {
    fn with_reader(reader: Box<dyn objstore::objectio::Reader>) -> Self {
        Self {
            readers: Arc::new(Mutex::new(VecDeque::from([reader]))),
            contexts: Arc::new(Mutex::new(Vec::new())),
            latest_context: Arc::new(Mutex::new(None)),
            open_errors: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    fn failing(message: &str) -> Self {
        Self {
            readers: Arc::new(Mutex::new(VecDeque::new())),
            contexts: Arc::new(Mutex::new(Vec::new())),
            latest_context: Arc::new(Mutex::new(None)),
            open_errors: Arc::new(Mutex::new(VecDeque::from([message.to_owned()]))),
        }
    }
}

impl Storage for CompressionTestStorage {
    fn WriteFile(&self, _: &Context, _: &str, _: &[u8]) -> anyhow::Result<()> {
        unreachable!()
    }
    fn ReadFile(&self, _: &Context, _: &str) -> anyhow::Result<Vec<u8>> {
        unreachable!()
    }
    fn FileExists(&self, _: &Context, _: &str) -> anyhow::Result<bool> {
        unreachable!()
    }
    fn DeleteFile(&self, _: &Context, _: &str) -> anyhow::Result<()> {
        unreachable!()
    }
    fn Open(
        &self,
        context: &Context,
        _: &str,
        _: Option<&objstore::storeapi::ReaderOption>,
    ) -> anyhow::Result<Box<dyn objstore::objectio::Reader>> {
        self.contexts.lock().unwrap().push(context.clone());
        *self.latest_context.lock().unwrap() = Some(context.clone());
        if let Some(message) = self.open_errors.lock().unwrap().pop_front() {
            return Err(anyhow::anyhow!(message));
        }
        self.readers
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("missing test reader"))
    }
    fn DeleteFiles(&self, _: &Context, _: &[String]) -> anyhow::Result<()> {
        unreachable!()
    }
    fn WalkDir(
        &self,
        _: &Context,
        _: Option<&objstore::storeapi::WalkOption>,
        _: &mut dyn FnMut(&str, i64) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        unreachable!()
    }
    fn URI(&self) -> String {
        "test://compression".to_owned()
    }
    fn Create(
        &self,
        _: &Context,
        _: &str,
        _: Option<&objstore::storeapi::WriterOption>,
    ) -> anyhow::Result<Box<dyn objstore::objectio::Writer>> {
        unreachable!()
    }
    fn Rename(&self, _: &Context, _: &str, _: &str) -> anyhow::Result<()> {
        unreachable!()
    }
    fn PresignFile(&self, _: &Context, _: &str, _: Duration) -> anyhow::Result<String> {
        unreachable!()
    }
    fn Close(&self) {}
}

fn compressed_bytes(compress_type: CompressType, content: &[u8]) -> Vec<u8> {
    if compress_type == CompressType::NoCompression {
        return content.to_vec();
    }
    let mut buffer = objstore::objectio::compressedio::new_buffer(64, compress_type);
    buffer.write_all(content).unwrap();
    buffer.close().unwrap();
    buffer.bytes()
}

#[test]
/// 写入明文后比对底层压缩内容，并用 GzDecoder 与包装 ReadFile 交叉验证。
fn test_with_compress_read_write_file() {
    let ctx = Context::default();
    let inner = MemoryStorage::default();
    let storage = WithCompression::new(
        inner.clone(),
        CompressType::Gzip,
        DecompressConfig::default(),
    );
    let name = "with-compress-test.txt.gz";
    let content = b"hello,world!";

    // 底层应看到压缩数据；包装层 ReadFile 应透明解压。
    storage.WriteFile(&ctx, name, content).unwrap();
    let compressed = inner.ReadFile(&ctx, name).unwrap();
    assert_ne!(compressed, content);
    let mut decoder = GzDecoder::new(compressed.as_slice());
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, content);
    assert_eq!(storage.ReadFile(&ctx, name).unwrap(), content);
}

#[test]
fn gzip_read_file_consumes_all_members_like_go() {
    let ctx = Context::default();
    let inner = MemoryStorage::default();
    let storage = WithCompression::new(
        inner.clone(),
        CompressType::Gzip,
        DecompressConfig::default(),
    );
    let mut compressed = gzip_member(b"first");
    compressed.extend(gzip_member(b"-second"));
    inner.WriteFile(&ctx, "members.gz", &compressed).unwrap();

    assert_eq!(
        storage.ReadFile(&ctx, "members.gz").unwrap(),
        b"first-second"
    );
}

#[test]
fn gzip_open_rejects_an_invalid_header_immediately_like_go() {
    let ctx = Context::default();
    let inner = MemoryStorage::default();
    inner.WriteFile(&ctx, "invalid.gz", b"not gzip").unwrap();
    let storage = WithCompression::new(inner, CompressType::Gzip, DecompressConfig::default());

    assert!(storage.Open(&ctx, "invalid.gz", None).is_err());
}

#[test]
fn test_with_compression_open_cleanup() {
    for close_error in [None, Some("close source failed")] {
        let state = Arc::new(ReaderState::default());
        let mut reader = CompressionTestReader::new(b"invalid gzip header".to_vec(), state.clone());
        reader.close_error = close_error.map(|message| (io::ErrorKind::Other, message.to_owned()));
        let inner = CompressionTestStorage::with_reader(Box::new(reader));
        let observed = inner.clone();
        let storage = WithCompression::new(inner, CompressType::Gzip, DecompressConfig::default());
        let parent = Context::default();

        let error = storage.Open(&parent, "invalid.gz", None).err().unwrap();
        assert!(error.to_string().contains("invalid gzip header"));
        if let Some(message) = close_error {
            assert!(error.to_string().contains(message));
        }
        assert_eq!(state.close_count.load(Ordering::SeqCst), 1);
        assert!(observed.contexts.lock().unwrap()[0].is_cancelled());
        assert!(!parent.is_cancelled());
    }
}

#[test]
fn test_with_compression_open_cancellation() {
    let inner = CompressionTestStorage::failing("open source failed");
    let observed = inner.clone();
    let storage = WithCompression::new(inner, CompressType::Gzip, DecompressConfig::default());
    let parent = Context::default();
    let error = storage.Open(&parent, "test.gz", None).err().unwrap();
    assert!(error.to_string().contains("open source failed"));
    assert!(observed.contexts.lock().unwrap()[0].is_cancelled());
    assert!(!parent.is_cancelled());

    let state = Arc::new(ReaderState::default());
    let context_slot = Arc::new(Mutex::new(None));
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let inner = CompressionTestStorage {
        readers: Arc::new(Mutex::new(VecDeque::from([Box::new(BlockingReader {
            context: context_slot.clone(),
            started: Some(started_tx),
            state: state.clone(),
        })
            as Box<dyn objstore::objectio::Reader>]))),
        contexts: Arc::new(Mutex::new(Vec::new())),
        latest_context: context_slot,
        open_errors: Arc::new(Mutex::new(VecDeque::new())),
    };
    let storage = WithCompression::new(
        inner,
        CompressType::Zstd,
        DecompressConfig {
            zstd_decode_concurrency: 2,
        },
    );
    let parent = Context::default();
    let mut reader = storage.Open(&parent, "test.zst", None).unwrap();
    started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    reader.close().unwrap();
    assert_eq!(state.close_count.load(Ordering::SeqCst), 1);
    assert!(!parent.is_cancelled());
}

#[test]
fn test_intercept_decompress_reader_close() {
    let content = b"hello,world!".repeat(1024);
    for compress_type in [
        CompressType::NoCompression,
        CompressType::Gzip,
        CompressType::Snappy,
        CompressType::Zstd,
    ] {
        for limited in [false, true] {
            let compressed = compressed_bytes(compress_type, &content);
            let state = Arc::new(ReaderState::default());
            let source = Box::new(CompressionTestReader::new(
                compressed.clone(),
                state.clone(),
            ));
            let config = DecompressConfig {
                zstd_decode_concurrency: 2,
            };
            let mut reader = if limited {
                new_limited_intercept_reader(source, compress_type, config, compressed.len() as i64)
                    .unwrap()
            } else {
                intercept_decompress_reader(source, compress_type, config).unwrap()
            };
            let mut first = [0; 1];
            reader.read_exact(&mut first).unwrap();
            assert_eq!(first[0], content[0]);
            reader.close().unwrap();
            assert_eq!(state.close_count.load(Ordering::SeqCst), 1);
        }
    }
}

#[test]
fn test_compress_reader_close_errors() {
    let mut compressed = gzip_member(b"hello,world!");
    compressed[10] = 0x07;
    let state = Arc::new(ReaderState::default());
    let mut source = CompressionTestReader::new(compressed, state.clone());
    source.close_error = Some((io::ErrorKind::Other, "close source failed".to_owned()));
    let mut reader = intercept_decompress_reader(
        Box::new(source),
        CompressType::Gzip,
        DecompressConfig::default(),
    )
    .unwrap();
    let mut output = Vec::new();
    let read_error = reader.read_to_end(&mut output).unwrap_err();
    let close_error = reader.close().unwrap_err();
    assert!(close_error.to_string().contains(&read_error.to_string()));
    assert!(close_error.to_string().contains("close source failed"));
    assert_eq!(state.close_count.load(Ordering::SeqCst), 1);
}

#[test]
fn test_intercept_decompress_reader_init_error() {
    let state = Arc::new(ReaderState::default());
    let source = CompressionTestReader::new(b"invalid gzip header".to_vec(), state.clone());
    let error = intercept_decompress_reader(
        Box::new(source),
        CompressType::Gzip,
        DecompressConfig::default(),
    )
    .err()
    .unwrap();
    assert!(error.to_string().contains("invalid gzip header"));
    assert_eq!(state.close_count.load(Ordering::SeqCst), 0);
    let (_, mut source) = error.into_parts();
    source.close().unwrap();
    assert_eq!(state.close_count.load(Ordering::SeqCst), 1);
}
