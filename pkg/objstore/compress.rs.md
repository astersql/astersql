# [`pkg/objstore/compress.rs`](./compress.rs)

## 文件定位

`WithCompression<S>` 保存底层 `Storage`、`CompressType` 和 `DecompressConfig`，实现一个与后端无关的压缩装饰器。

## 核心职责

- `WithCompression<S>` 保存底层 `Storage`、`CompressType` 和 `DecompressConfig`，实现一个与后端无关的压缩装饰器。
- `CompressionStorage<S>` 把“原样存储”与“压缩装饰存储”收敛为同一个具体返回类型，使 `with_compression` 能在无压缩时避免多余包装。
- 只有数据通道被改写：`WriteFile`、`ReadFile`、`Create` 和 `Open` 处理压缩/解压；存在性检查、删除、遍历、URI、重命名、预签名和关闭均委派给底层存储。
- `CompressReader` 适配解压流和 `objectio::Reader` 的 `Read + Seek + close + file_size` 合同，明确限制 seek 和文件大小能力。
- `new_limited_intercept_reader` 允许在解压前限制从底层读取的字节数；因而正数 `limit` 针对的是压缩输入流，不是解压后的输出长度。

## 主要符号

- `HARDCODED_CHUNK_SIZE: usize = 5 * 1024 * 1024`：`Create` 路径的固定 5 MiB 分块大小，对应 Go 侧 `s3like.HardcodedChunkSize`。
- `WithCompression<S: storeapi::Storage>`：核心装饰器。`new` 接收所有配置；`inner` 借用底层存储；`into_inner` 消耗装饰器并取回底层存储。
- `CompressionStorage<S>` 与 `with_compression`：`NoCompression` 产生 `Plain(S)`，其他类型产生 `Compressed(WithCompression<S>)`；枚举的 `Storage` 实现仅按变体分派所有方法。
- `impl Storage for WithCompression<S>`：定义整文件与流式读写的真实行为；即使直接用 `WithCompression::new(..., NoCompression, ...)` 构造，其四个数据通道也会短路或返回原 reader/writer。
- `ReaderWithCancel`：保存本次 `Open` 的子 `Context` 与解压 reader；关闭时先取消子上下文，再关闭解压链，不会取消调用方父上下文。
- `SharedObjectReader(Arc<Mutex<Box<dyn objectio::Reader>>>)`：让可发送到 Zstd worker 的解压器持有 `Read` 视图，同时让外层 `CompressReader` 保留对同一底层 reader 的 seek/close 控制。
- `CompressReader { decoder, source }`：`Read` 委派给可关闭解码器，只接受 `SeekFrom::Current(0)`；`close` 先停止并释放解码器，再关闭原 reader，且合并两边错误。
- `InterceptError`：解压器初始化失败时同时返回错误与仍归调用方所有的源 reader，使 `WithCompression::Open` 能按“先取消、再关闭源”的顺序清理。
- `intercept_decompress_reader`：普通解压拦截入口；`NoCompression` 保持 reader 的原有功能与具体类型包装层数。
- `new_limited_intercept_reader`：负数拒绝，0 委派给普通拦截，正数用 `Read::take` 限制底层输入后再按需解压。
- `SharedBuffer(Arc<Mutex<Vec<u8>>>)`：`WriteFile` 整文件压缩的共享内存目标；`bytes` 克隆最终压缩字节。
- 解压路径统一复用 `objectio::compressedio::new_reader`，获得实现 `DecompressReader` 的显式可关闭句柄。

## 执行流程

1. 调用者用 `with_compression` 选择透传或装饰存储，也可直接构造 `WithCompression` 以便后续取回 inner storage。
2. `WriteFile` 在开启压缩时创建 `SharedBuffer`，通过 `objectio::compressedio::new_writer` 写入全部明文，显式 `close` 以完成压缩帧，然后把完整压缩结果一次交给底层 `WriteFile`。
3. `ReadFile` 先从底层取回全部压缩字节，用 `compressedio::new_reader` 包装 `Cursor<Vec<u8>>`，再 `read_to_end` 产生明文；无论读取成功或失败都显式关闭 decoder，并合并读取/关闭错误。
4. `Create` 把完整 `WriterOption` 原样传给底层（包括本地 `DirectIO`），再在开启压缩时将所得 writer 交给 `objectio::new_buffered_writer`；该 writer 在 5 MiB 分块上压缩并上传，关闭时刷出尾块并关闭底层 writer。
5. `Open` 从父 `Context` 创建可独立取消的子上下文，并用它打开底层 reader。初始化失败时取消子上下文并关闭源；成功时返回 `ReaderWithCancel`。解压器从 `SharedObjectReader` 读取，`CompressReader` 暴露解压字节，但当前位置查询反映的是底层压缩流偏移。
6. 限长读取中，`limit < 0` 立即失败，`limit == 0` 与普通拦截相同，`limit > 0` 则先以 `take(limit)` 截断底层字节，然后选择透传或解压。

## 数据与状态

`WithCompression` 的状态在构造后不变：底层存储、codec 类型和可克隆的解压配置。`CompressionStorage` 的变体也在构造时固定。每次 `WriteFile` 会新建一个与压缩输出同级大小的 `Vec<u8>`，随后 `bytes()` 再克隆一份交给底层；`ReadFile` 同时持有底层压缩 `Vec` 和逐步增长的解压输出 `Vec`。因此这两个 API 是整文件内存路径，大对象应优先走 `Create`/`Open`。

`SharedObjectReader` 通过 `Arc<Mutex<_>>` 共享 reader：同步 codec 和异步 Zstd worker 都通过同一互斥边界读取，外层仅在 decoder 停止后关闭 source。`CompressReader.decoder` 持有可关闭解码状态，`source` 持有底层资源句柄。它没有缓存“已解压字节数”，所以 `SeekFrom::Current(0)` 查询的不是逻辑明文位置。

`DecompressConfig::zstd_decode_concurrency` 由共享的 `compressedio::new_reader` 解释：值为 1 使用同步惰性 reader，其他值使用后台 Zstd reader。异步关闭依赖 `ReaderWithCancel` 先取消源上下文，使阻塞的源读取或重试返回，再等待 decoder worker。

## 依赖与调用关系

上游方面，RustCodeGraph 将本文件标记为被 13 个文件使用，但对四个精确入口的 `callers` 查询未返回静态调用边。原始引用搜索确认，当前可见的 Rust 直接使用主要在测试中：

- `pkg/objstore/compress_test.rs` 直接构造 `WithCompression`，覆盖整文件 Gzip 读写、多 member Gzip 以及非法 header。
- `pkg/objstore/objectio/writer_test.rs::get_store` 调用 `with_compression`，在对象 writer 测试中同时支持透传与压缩存储。
- `pkg/objstore/azblob_1_aster_unit_test.rs` 用 `WithCompression` 做组合行为校验。

Go 主链则明确有生产调用：`pkg/lightning/mydump/parser.go` 和 `reader.go` 用 `WithCompression`，`loader.go` 用 `NewLimitedInterceptReader`，`pkg/executor/load_data.go` 用 `InterceptDecompressReader`，`dumpling/export/writer_util.go` 用 `WithCompression(...).Create`。因此 Rust 文件是这一 Go 合同的移植实现，但本次证据不支持声称它已接入对应 Rust 生产主链。

下游方面，存储操作全部依赖 `storeapi::Storage`；流式句柄依赖 `objectio::{Reader, Writer}`；压缩写路径依赖 `objectio::compressedio::new_writer`、`objectio::new_buffered_writer`；解压路径统一调用 `objectio::compressedio::new_reader`。`lock_unpoisoned` 来自 `crate::azblob`，用于处理共享 reader/buffer 的 mutex 中毒。

## 错误处理与边界

- 所有底层 `Storage` 错误和 `io::Error` 通过 `anyhow::Result` 与 `?` 原样向上传播；本文件不重试、不回滚已写入的块。
- 压缩/解压工厂意外返回 `None` 时，整文件写路径报 `compression writer is unavailable`，读路径报 `decompression reader is unavailable`。正常的非 `NoCompression` 枚举分支均应产生 codec。
- Gzip 在构造 decoder 时检查 header，故 `Open` 对显然非法输入立即失败；后续 CRC、截断或 Snappy/Zstd 解码错误可在读取过程中才出现。
- `Open` 失败会取消本次独立子上下文；若 decoder 初始化失败还会关闭已打开的 source。初始化错误与 source close 错误、decoder close 错误与 source close 错误都会同时保留在最终错误文本中。
- `MultiGzDecoder` 读取连接的多个 Gzip member，与 Go gzip reader 默认 multistream 行为对齐。
- `new_limited_intercept_reader` 拒绝负数；若正数限制在一个压缩帧中间截断，解压读取应从 codec 获得截断/数据错误，本层不尝试补齐。
- 包装后只允许 `SeekFrom::Current(0)`；任何实际移动都返回 `InvalidInput`。`file_size` 固定返回 `Unsupported`，因为本层既没有明文大小元数据，也不把压缩对象大小冒充为逻辑大小。
- `Create` 只有在成功创建底层 writer 后才加包装；调用者必须调用 writer `close` 才能刷出压缩尾块并完成对象。
- `DirectIO` 不在压缩层解释；它在底层本地 writer 创建时生效。压缩 writer 的块大小仍固定为 5 MiB，不能把它误认为覆盖本地直接 I/O 的 `PartSize` 对齐缓冲。

## 并发与资源生命周期

`WithCompression<S>` 可满足 `Storage: Send + Sync` 是因为其持有的 `S` 必须满足该约束，而配置是普通值。每次方法调用创建自己的 codec 和缓冲，装饰器本身没有跨请求的可变压缩状态。

`SharedBuffer` 用 `Arc<Mutex<Vec<u8>>>` 是因为压缩 writer 持有缓冲的克隆，而 `WriteFile` 在 writer 关闭后还需读取该缓冲。`SharedObjectReader` 同样使用 `Arc<Mutex<_>>`，以满足后台 Zstd worker 的 `Send` 要求。互斥锁不能自行打断阻塞读取，因此关闭顺序必须是“取消子上下文 → decoder close/join → source close”。

资源关闭不依赖本文件自定义的 `Drop`：整文件解压和压缩都显式关闭 codec，流式 writer 由调用者关闭，`ReaderWithCancel`/`CompressReader` 依次取消、停止 decoder、关闭 source，`WithCompression::Close` 转发到底层 storage。丢弃流式 writer/reader 不能视为已完成协议级 close。

## 与 Go 版本的对应关系

两边共同的核心合同包括：无压缩透传；整文件先压缩后存储/先读取后解压；流式 reader 仅允许查询底层当前偏移；不支持文件大小；负限制报错；正限制在解压前生效。

已确认的差异与迁移边界是：

- Go `WithCompression` 在 `NoCompression` 时直接返回原 interface；Rust 为保持具体返回类型，用 `CompressionStorage::Plain` 表达同样语义。直接使用 Rust `WithCompression::new` 则仍会存在一层装饰器，但关键方法内部短路。
- Go `Create` 会检查底层 writer 是否已是 `*objectio.BufferedWriter` 并先 `GetWriter()` 解包，避免双层缓冲；Rust `Create` 直接包装返回的 `Box<dyn Writer>`，没有等价的运行时解包。若底层 Rust 后端已返回 `BufferedWriter`，分块、统计或 close 时序可与 Go 不同，扩展时必须专门验证。
- Go 与 Rust 都通过通用 `compressedio.NewReader/new_reader` 获得可关闭 decoder，并按配置选择 Zstd 解码路径。Rust 额外用 `ReaderWithCancel` 表达 Go `context.WithCancel` 返回的取消函数。
- Go 文件后半还定义 `flushStorageWriter` 及访问统计逻辑；Rust `compress.rs` 没有这组符号，流式写的缓冲与可选 `AccessStats` 能力在 `pkg/objstore/objectio/writer.rs` 中实现。
- Go 返回 PingCAP 分类错误（如 `ErrStorageInvalidConfig`、`ErrUnsupportedOperation`）；Rust 用 `anyhow` 与 `io::ErrorKind::{InvalidInput, Unsupported, InvalidData}` 表达对应边界，错误类型身份并非一一相同。

## 扩展指南

- 增加压缩格式时，至少同步 `objectio::CompressType`、`objectio::compressedio::{new_reader,new_writer}` 与 buffered-writer 的压缩 buffer；同时更新独立的 `pkg/objstore/compress_test.rs`，不应只让整文件或只让流式路径支持新格式。
- 改动解压配置或 worker 模型时，必须保持“先取消源、再等待 decoder、最后关闭 source”的顺序，并为 Zstd `zstd_decode_concurrency == 1` 和异步值分别验证关闭行为。
- 扩展 seek 必须先定义逻辑偏移还是压缩偏移。普通 codec 不支持任意明文 seek；安全方案通常需重建 decoder 并从已知 frame/index 边界恢复，而不是直接转发底层 seek。
- 修改 limit 语义时，先确认它是“最多读取压缩字节”还是“最多产生明文字节”；当前是前者。需在独立测试文件中覆盖负数、0、恰好 frame 边界和截断 frame。
- 修改 `Create` 时必须验证底层已是 `BufferedWriter` 的情形，并与 Go 的解包意图对齐；关注是否双重分块、访问统计是否重复、尾块与底层 close 的顺序。
- 整文件 API 的内存占用与额外克隆是性能风险。若要优化 `SharedBuffer::bytes` 的克隆，需保证 codec 已 close 且无其他强引用，并保留错误时不向底层提交不完整对象的不变量。
- 测试仍应位于独立 `pkg/objstore/compress_test.rs`，不要内嵌回生产文件；需跨 writer 层验证时可同步 `pkg/objstore/objectio/writer_test.rs`。
