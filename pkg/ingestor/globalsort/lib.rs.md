# `pkg/ingestor/globalsort/lib.rs`

## 文件定位

这是 globalsort crate 的入口与基础数据模型文件。它注册生产模块和独立测试模块，定义全局排序共用的错误、KV/文件统计类型、对象存储抽象与内存测试存储，并提供基础编解码辅助。

## 核心职责

- 通过 `Storage` 统一对象读取、写入、流式打开、创建、列举与批量删除。
- 通过 `Error`/`Result` 统一取消、关闭、重复键、参数、数据和内存错误。
- 定义 `KvPair`、`FilePair`、`MultipleFilesStat`、`WriterSummary`、`ConflictInfo` 等跨 reader、writer、merge 使用的数据结构。
- 用 `MemoryStorage` 为独立 Rust 测试提供线程安全的进程内对象集合。

## 主要符号

- `Storage: Send + Sync`：生产与测试存储边界。`list_prefix` 返回完整快照；`walk_files` 将文件名逐个交给回调，真实对象存储应覆盖它并接到分页遍历。默认实现先取 `list_prefix` 快照，保留内存 fixture 的兼容性和锁安全。
- `ObjectWriter`：带显式 `finish` 的写入器；默认 `BufferedObjectWriter` 在完成时调用 `Storage::write`。
- `MemoryStorage`：`RwLock<BTreeMap<String, Vec<u8>>>` 后端，列举顺序稳定，读写和删除均克隆或修改拥有型数据。
- `RecordFormat`：区分旧 Rust fixture 的小端 `u32` 长度头和生产 Go 的大端 `u64` 长度头。
- `encode_kvs`、`decode_kvs`：旧 fixture 的 KV 二进制编解码。

## 执行流程

生产 reader/writer 持有 `&dyn Storage`，按需调用 `open`、`open_at`、`create` 或整对象读写。批量清理从 `util.rs::CleanUpFilesInDirectories` 进入后调用 `walk_files`；每个文件名在回调存活期内被消费，回调错误立即终止遍历。对真实对象存储，这允许列举分页与删除批次交错执行，不要求先构造完整文件名列表。

未覆盖 `walk_files` 的内存或旧测试实现走默认路径：先由 `list_prefix` 生成拥有型 `Vec<String>`，再逐项回调。默认实现不会在持有 `MemoryStorage` 读锁时调用删除回调，因此避免遍历中批量删除造成同一 `RwLock` 的写锁重入。

## 数据与状态

`MemoryStorage` 的唯一共享状态是 `Arc<RwLock<BTreeMap<...>>>`；克隆实例共享同一对象集合。生产 `Storage` 的资源状态由各适配器拥有。本文件的数据统计类型使用拥有型 `Vec`/`String`，跨模块传递时不借用存储回调中的临时路径。

## 依赖与调用关系

向上，engine、merge、reader、split、DXF import-into 与 session 运行时消费这里的存储和数据类型。向下，本文件只依赖标准库；具体对象存储适配器在调用 crate 中把 `storeapi::Storage::WalkDir`、范围 reader 和 writer 转成这里的同步接口。

`walk_files` 是提交 `e722f8f15411cd83b274306c3eb038de503b40b5` 的最小局部接线：没有它，`util.rs` 只能调用返回完整 `Vec` 的 `list_prefix`，无法观察“遍历中满批即删除”的核心行为。

## 错误处理与边界

所有存储方法通过本 crate 的 `Result` 传播错误。`walk_files` 规定扫描错误和回调错误都终止遍历；已经成功删除的批次不回滚。默认 `open`/`open_at` 会缓冲或顺序跳过，真实大对象后端必须覆盖，以免退化为整对象驻留内存。

## 并发与资源生命周期

`Storage: Send + Sync` 允许共享引用跨线程，但不承诺操作原子性或批量事务。`walk_files` 的可变回调在一次同步遍历中串行调用，存储实现不得在返回后保留它。`ObjectWriter::finish` 是发布缓冲对象的生命周期边界。

## 与 Go 版本的对应关系

Go `storeapi.Storage` 直接提供 `WalkDir`；Rust globalsort 采用较窄的本地 trait。`walk_files` 对应 Go 在清理路径使用的逐对象回调，默认快照仅用于旧 fixture 兼容。错误和取消在 Rust 中由 `Error` variant 表达，而非 `context.Context`。

## 扩展指南

新增真实对象存储适配器时，应覆盖 `walk_files` 并直接转发分页/目录遍历回调，不能先收集完整列表；同步验证回调错误、取消、满批删除和最终不足批。新增 trait 方法应优先提供安全默认值，并检查测试替身和装饰器是否需要更强实现。
