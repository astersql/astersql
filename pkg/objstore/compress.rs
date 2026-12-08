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

// 对象存储压缩包装：在读写路径上透明应用 Gzip/Snappy/Zstd。
//
// `WithCompression` 包装下层 `Storage`；`CompressionStorage` 在无压缩时退化为透传。
// 流式 Open/Create 通过拦截 Reader/Writer 完成解压与压缩。

use std::fmt;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;

use crate::azblob::lock_unpoisoned;
use crate::{objectio, storeapi};

/// 流式压缩写缓冲块大小（5 MiB），与 Go 侧硬编码一致。
const HARDCODED_CHUNK_SIZE: usize = 5 * 1024 * 1024;

/// 带压缩类型与解压配置的存储装饰器。
pub struct WithCompression<S: storeapi::Storage> {
    storage: S,
    compress_type: objectio::CompressType,
    decompress_config: objectio::compressedio::DecompressConfig,
}

impl<S: storeapi::Storage> WithCompression<S> {
    /// 构造压缩包装；`compress_type` 为 `NoCompression` 时写路径仍可走压缩分支短路。
    pub fn new(
        storage: S,
        compress_type: objectio::CompressType,
        decompress_config: objectio::compressedio::DecompressConfig,
    ) -> Self {
        Self {
            storage,
            compress_type,
            decompress_config,
        }
    }

    /// 拆出底层存储，丢弃压缩配置。
    pub fn into_inner(self) -> S {
        self.storage
    }

    /// 借用底层存储。
    pub fn inner(&self) -> &S {
        &self.storage
    }
}

/// 可能是纯透传或已包装压缩的存储枚举，便于统一实现 `Storage`。
pub enum CompressionStorage<S: storeapi::Storage> {
    Plain(S),
    Compressed(WithCompression<S>),
}

/// 按压缩类型选择 `Plain` 或 `Compressed` 变体。
pub fn with_compression<S: storeapi::Storage>(
    storage: S,
    compress_type: objectio::CompressType,
    config: objectio::compressedio::DecompressConfig,
) -> CompressionStorage<S> {
    if compress_type == objectio::CompressType::NoCompression {
        CompressionStorage::Plain(storage)
    } else {
        CompressionStorage::Compressed(WithCompression::new(storage, compress_type, config))
    }
}

impl<S: storeapi::Storage> storeapi::Storage for WithCompression<S> {
    fn WriteFile(&self, ctx: &objectio::Context, name: &str, data: &[u8]) -> Result<()> {
        if self.compress_type == objectio::CompressType::NoCompression {
            return self.storage.WriteFile(ctx, name, data);
        }
        // 先压到内存缓冲，再把压缩字节写入底层对象。
        let buffer = SharedBuffer::default();
        let mut writer =
            objectio::compressedio::new_writer(self.compress_type, Box::new(buffer.clone()))
                .ok_or_else(|| anyhow::anyhow!("compression writer is unavailable"))?;
        writer.write_all(data)?;
        writer.close()?;
        self.storage.WriteFile(ctx, name, &buffer.bytes())
    }

    fn ReadFile(&self, ctx: &objectio::Context, name: &str) -> Result<Vec<u8>> {
        let data = self.storage.ReadFile(ctx, name)?;
        if self.compress_type == objectio::CompressType::NoCompression {
            return Ok(data);
        }
        let mut reader = objectio::compressedio::new_reader(
            self.compress_type,
            self.decompress_config.clone(),
            Box::new(Cursor::new(data)),
        )?
        .ok_or_else(|| anyhow::anyhow!("decompression reader is unavailable"))?;
        let mut output = Vec::new();
        let read_result = reader.read_to_end(&mut output);
        let close_result = reader.close();
        match (read_result, close_result) {
            (Ok(_), Ok(())) => Ok(output),
            (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error.into()),
            (Err(read_error), Err(close_error)) => Err(anyhow::Error::new(AppendedError {
                primary: read_error.into(),
                secondary: close_error,
            })),
        }
    }

    fn FileExists(&self, ctx: &objectio::Context, name: &str) -> Result<bool> {
        self.storage.FileExists(ctx, name)
    }

    fn DeleteFile(&self, ctx: &objectio::Context, name: &str) -> Result<()> {
        self.storage.DeleteFile(ctx, name)
    }

    fn Open(
        &self,
        ctx: &objectio::Context,
        path: &str,
        option: Option<&storeapi::ReaderOption>,
    ) -> Result<Box<dyn objectio::Reader>> {
        let reader_context = ctx.child();
        let reader = match self.storage.Open(&reader_context, path, option) {
            Ok(reader) => reader,
            Err(error) => {
                reader_context.cancel();
                return Err(error);
            }
        };
        match intercept_decompress_reader(
            reader,
            self.compress_type,
            self.decompress_config.clone(),
        ) {
            Ok(reader) => Ok(Box::new(ReaderWithCancel {
                reader,
                context: reader_context,
            })),
            Err(error) => {
                reader_context.cancel();
                let (primary, mut reader) = error.into_parts();
                match reader.close() {
                    Ok(()) => Err(primary),
                    Err(secondary) => Err(anyhow::Error::new(AppendedError { primary, secondary })),
                }
            }
        }
    }

    fn DeleteFiles(&self, ctx: &objectio::Context, names: &[String]) -> Result<()> {
        self.storage.DeleteFiles(ctx, names)
    }

    fn WalkDir(
        &self,
        ctx: &objectio::Context,
        option: Option<&storeapi::WalkOption>,
        callback: &mut dyn FnMut(&str, i64) -> Result<()>,
    ) -> Result<()> {
        self.storage.WalkDir(ctx, option, callback)
    }

    fn URI(&self) -> String {
        self.storage.URI()
    }

    fn Create(
        &self,
        ctx: &objectio::Context,
        path: &str,
        option: Option<&storeapi::WriterOption>,
    ) -> Result<Box<dyn objectio::Writer>> {
        let writer = self.storage.Create(ctx, path, option)?;
        if self.compress_type == objectio::CompressType::NoCompression {
            return Ok(writer);
        }
        // 流式 Create：用固定块大小缓冲后再压缩写出。
        Ok(Box::new(objectio::new_buffered_writer(
            writer,
            HARDCODED_CHUNK_SIZE,
            self.compress_type,
            None,
        )))
    }

    fn Rename(
        &self,
        ctx: &objectio::Context,
        old_file_name: &str,
        new_file_name: &str,
    ) -> Result<()> {
        self.storage.Rename(ctx, old_file_name, new_file_name)
    }

    fn PresignFile(
        &self,
        ctx: &objectio::Context,
        file_name: &str,
        expire: Duration,
    ) -> Result<String> {
        self.storage.PresignFile(ctx, file_name, expire)
    }

    fn Close(&self) {
        self.storage.Close();
    }
}

impl<S: storeapi::Storage> storeapi::Storage for CompressionStorage<S> {
    fn WriteFile(&self, ctx: &objectio::Context, name: &str, data: &[u8]) -> Result<()> {
        match self {
            Self::Plain(storage) => storage.WriteFile(ctx, name, data),
            Self::Compressed(storage) => storage.WriteFile(ctx, name, data),
        }
    }
    fn ReadFile(&self, ctx: &objectio::Context, name: &str) -> Result<Vec<u8>> {
        match self {
            Self::Plain(storage) => storage.ReadFile(ctx, name),
            Self::Compressed(storage) => storage.ReadFile(ctx, name),
        }
    }
    fn FileExists(&self, ctx: &objectio::Context, name: &str) -> Result<bool> {
        match self {
            Self::Plain(storage) => storage.FileExists(ctx, name),
            Self::Compressed(storage) => storage.FileExists(ctx, name),
        }
    }
    fn DeleteFile(&self, ctx: &objectio::Context, name: &str) -> Result<()> {
        match self {
            Self::Plain(storage) => storage.DeleteFile(ctx, name),
            Self::Compressed(storage) => storage.DeleteFile(ctx, name),
        }
    }
    fn Open(
        &self,
        ctx: &objectio::Context,
        path: &str,
        option: Option<&storeapi::ReaderOption>,
    ) -> Result<Box<dyn objectio::Reader>> {
        match self {
            Self::Plain(storage) => storage.Open(ctx, path, option),
            Self::Compressed(storage) => storage.Open(ctx, path, option),
        }
    }
    fn DeleteFiles(&self, ctx: &objectio::Context, names: &[String]) -> Result<()> {
        match self {
            Self::Plain(storage) => storage.DeleteFiles(ctx, names),
            Self::Compressed(storage) => storage.DeleteFiles(ctx, names),
        }
    }
    fn WalkDir(
        &self,
        ctx: &objectio::Context,
        option: Option<&storeapi::WalkOption>,
        callback: &mut dyn FnMut(&str, i64) -> Result<()>,
    ) -> Result<()> {
        match self {
            Self::Plain(storage) => storage.WalkDir(ctx, option, callback),
            Self::Compressed(storage) => storage.WalkDir(ctx, option, callback),
        }
    }
    fn URI(&self) -> String {
        match self {
            Self::Plain(storage) => storage.URI(),
            Self::Compressed(storage) => storage.URI(),
        }
    }
    fn Create(
        &self,
        ctx: &objectio::Context,
        path: &str,
        option: Option<&storeapi::WriterOption>,
    ) -> Result<Box<dyn objectio::Writer>> {
        match self {
            Self::Plain(storage) => storage.Create(ctx, path, option),
            Self::Compressed(storage) => storage.Create(ctx, path, option),
        }
    }
    fn Rename(&self, ctx: &objectio::Context, old: &str, new: &str) -> Result<()> {
        match self {
            Self::Plain(storage) => storage.Rename(ctx, old, new),
            Self::Compressed(storage) => storage.Rename(ctx, old, new),
        }
    }
    fn PresignFile(&self, ctx: &objectio::Context, file: &str, expire: Duration) -> Result<String> {
        match self {
            Self::Plain(storage) => storage.PresignFile(ctx, file, expire),
            Self::Compressed(storage) => storage.PresignFile(ctx, file, expire),
        }
    }
    fn Close(&self) {
        match self {
            Self::Plain(storage) => storage.Close(),
            Self::Compressed(storage) => storage.Close(),
        }
    }
}

struct ReaderWithCancel {
    reader: Box<dyn objectio::Reader>,
    context: objectio::Context,
}

impl Read for ReaderWithCancel {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.reader.read(output)
    }
}

impl Seek for ReaderWithCancel {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.reader.seek(position)
    }
}

impl objectio::Reader for ReaderWithCancel {
    fn close(&mut self) -> io::Result<()> {
        // 先打断源读取与重试，再等待解码器 worker 停止。
        self.context.cancel();
        self.reader.close()
    }

    fn file_size(&self) -> io::Result<i64> {
        self.reader.file_size()
    }
}

struct AppendedError {
    primary: anyhow::Error,
    secondary: io::Error,
}

impl fmt::Debug for AppendedError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AppendedError")
            .field("primary", &self.primary.to_string())
            .field("secondary", &self.secondary.to_string())
            .finish()
    }
}

impl fmt::Display for AppendedError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}; {}", self.primary, self.secondary)
    }
}

impl std::error::Error for AppendedError {}

struct MultipleIoErrors(io::Error, io::Error);

impl fmt::Debug for MultipleIoErrors {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("MultipleIoErrors")
            .field(&self.0.to_string())
            .field(&self.1.to_string())
            .finish()
    }
}

impl fmt::Display for MultipleIoErrors {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}; {}", self.0, self.1)
    }
}

impl std::error::Error for MultipleIoErrors {}

fn combine_io_errors(first: io::Result<()>, second: io::Result<()>) -> io::Result<()> {
    match (first, second) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(first), Err(second)) => Err(io::Error::other(MultipleIoErrors(first, second))),
    }
}

#[derive(Clone)]
/// 可共享的对象 Reader，供解压流与 Seek 同时持有同一底层句柄。
struct SharedObjectReader(Arc<Mutex<Box<dyn objectio::Reader>>>);

impl SharedObjectReader {
    fn close(&self) -> io::Result<()> {
        lock_unpoisoned(&self.0).close()
    }

    fn into_inner(self) -> Box<dyn objectio::Reader> {
        let mutex = Arc::try_unwrap(self.0)
            .unwrap_or_else(|_| panic!("decompressor retained the source after init failure"));
        mutex
            .into_inner()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

impl Read for SharedObjectReader {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        lock_unpoisoned(&self.0).read(output)
    }
}

impl Seek for SharedObjectReader {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        lock_unpoisoned(&self.0).seek(position)
    }
}

struct PassthroughDecoder(Option<Box<dyn Read + Send>>);

impl Read for PassthroughDecoder {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.0
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "reader is closed"))?
            .read(output)
    }
}

impl objectio::compressedio::DecompressReader for PassthroughDecoder {
    fn close(&mut self) -> io::Result<()> {
        self.0.take();
        Ok(())
    }
}

/// 解压拦截 Reader：读走解压流，Seek 仅支持探测当前位置。
struct CompressReader {
    decoder: Option<Box<dyn objectio::compressedio::DecompressReader>>,
    source: SharedObjectReader,
}

impl Read for CompressReader {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.decoder
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "reader is closed"))?
            .read(output)
    }
}

impl Seek for CompressReader {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        // 仅允许 Current(0) 探测位置，其他 Seek 与 Go 一样不支持。
        if position == SeekFrom::Current(0) {
            self.source.seek(position)
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("compressReader doesn't support Seek now: {position:?}"),
            ))
        }
    }
}

impl objectio::Reader for CompressReader {
    fn close(&mut self) -> io::Result<()> {
        let decoder_result = match self.decoder.as_mut() {
            Some(decoder) => decoder.close(),
            None => Ok(()),
        };
        // decoder 已停止后再关闭 source，避免后台 worker 与 source.Close 竞态。
        self.decoder.take();
        combine_io_errors(decoder_result, self.source.close())
    }

    fn file_size(&self) -> io::Result<i64> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "compressReader doesn't support GetFileSize now",
        ))
    }
}

/// 解压器初始化失败；保留输入 reader 的所有权，交由调用者决定何时关闭。
pub struct InterceptError {
    error: anyhow::Error,
    reader: Box<dyn objectio::Reader>,
}

impl InterceptError {
    fn new(error: impl Into<anyhow::Error>, reader: Box<dyn objectio::Reader>) -> Self {
        Self {
            error: error.into(),
            reader,
        }
    }

    pub fn into_parts(self) -> (anyhow::Error, Box<dyn objectio::Reader>) {
        (self.error, self.reader)
    }
}

impl fmt::Debug for InterceptError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InterceptError")
            .field("error", &self.error.to_string())
            .finish_non_exhaustive()
    }
}

impl fmt::Display for InterceptError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.error, formatter)
    }
}

impl std::error::Error for InterceptError {}

/// 在已有 Reader 外包一层解压；无压缩时原样返回。
pub fn intercept_decompress_reader(
    reader: Box<dyn objectio::Reader>,
    compress_type: objectio::CompressType,
    config: objectio::compressedio::DecompressConfig,
) -> std::result::Result<Box<dyn objectio::Reader>, InterceptError> {
    if compress_type == objectio::CompressType::NoCompression {
        return Ok(reader);
    }
    let source = SharedObjectReader(Arc::new(Mutex::new(reader)));
    let decompressor =
        match objectio::compressedio::new_reader(compress_type, config, Box::new(source.clone())) {
            Ok(Some(decompressor)) => decompressor,
            Ok(None) => {
                let reader = source.into_inner();
                return Err(InterceptError::new(
                    anyhow::anyhow!("decompression reader is unavailable"),
                    reader,
                ));
            }
            Err(error) => {
                let reader = source.into_inner();
                return Err(InterceptError::new(error, reader));
            }
        };
    Ok(Box::new(CompressReader {
        decoder: Some(decompressor),
        source,
    }))
}

/// 带字节上限的解压拦截；`limit==0` 退化为普通拦截，负数报错。
pub fn new_limited_intercept_reader(
    reader: Box<dyn objectio::Reader>,
    compress_type: objectio::CompressType,
    config: objectio::compressedio::DecompressConfig,
    limit: i64,
) -> std::result::Result<Box<dyn objectio::Reader>, InterceptError> {
    if limit < 0 {
        return Err(InterceptError::new(
            anyhow::anyhow!("compressReader doesn't support negative limit, n: {limit}"),
            reader,
        ));
    }
    if limit == 0 {
        return intercept_decompress_reader(reader, compress_type, config);
    }
    let source = SharedObjectReader(Arc::new(Mutex::new(reader)));
    let limited: Box<dyn Read + Send> = Box::new(source.clone().take(limit as u64));
    let decoder: Box<dyn objectio::compressedio::DecompressReader> =
        if compress_type == objectio::CompressType::NoCompression {
            Box::new(PassthroughDecoder(Some(limited)))
        } else {
            match objectio::compressedio::new_reader(compress_type, config, limited) {
                Ok(Some(decoder)) => decoder,
                Ok(None) => {
                    let reader = source.into_inner();
                    return Err(InterceptError::new(
                        anyhow::anyhow!("decompression reader is unavailable"),
                        reader,
                    ));
                }
                Err(error) => {
                    let reader = source.into_inner();
                    return Err(InterceptError::new(error, reader));
                }
            }
        };
    Ok(Box::new(CompressReader {
        decoder: Some(decoder),
        source,
    }))
}

#[derive(Clone, Default)]
/// 线程安全内存缓冲，供整文件压缩后再一次性 WriteFile。
struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

impl SharedBuffer {
    fn bytes(&self) -> Vec<u8> {
        lock_unpoisoned(&self.0).clone()
    }
}

impl Write for SharedBuffer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        lock_unpoisoned(&self.0).extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
