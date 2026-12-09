# `pkg/executor/slow_query_cache.rs`

## 文件定位

实现进程级慢查询明文缓存。它只为已写入脱敏慢日志的直接、非 prepared `SELECT` 暂存原始 SQL，供 `INFORMATION_SCHEMA.SLOW_QUERY` 与 `CLUSTER_SLOW_QUERY` 的 `In_memory_original_query` 列按慢日志键回查；磁盘慢日志仍只保存脱敏文本。

## 核心职责

- 以 `Txn_start_ts + Query_time + Digest 前十字符` 组成与 Go 相同的 `slowQueryKey`。
- 用固定容量环形数组保存最近条目，并同时受 50,000 条和 50 MiB 两个上限约束。
- 通过容量为 10 的非阻塞写队列接收 SQL；队列满时丢弃缓存写入，不影响慢日志本身。
- 通过容量为 100 的读队列批量查询原文；worker 优先处理等待读请求。
- 在诊断模式或 worker 未启动时保持无副作用，读取返回 `None`。

## 主要符号

- `slowQueryKey`：缓存键；`queryTimeBits` 保存 `f64` 的精确位模式，使键可哈希且与慢日志解析值一致。
- `slowQueryStore`：环形数据、最新位置索引、写位置、冻结状态和内存计数的单线程可变核心。
- `slowQueryCache`：封装 worker 生命周期、同步队列、队列计数与共享 store。
- `StartSlowQueryCache`、`globalSlowQueryCache`：幂等启动和进程级 `OnceLock` 入口。
- `slowQueryKeyOf`、`slowQueryTimeKey`：分别规范 digest 和把 `Duration` 转成慢日志 `Query_time` 浮点值。
- `SlowQueryCacheReadError`：区分调用方取消与 worker 已停止。

## 执行流程

1. server 启动时调用 `StartSlowQueryCache`；诊断模式直接跳过。
2. adapter/session 在慢查询满足脱敏与语句类型边界后调用 `putIntoCache`，使用 `try_send` 非阻塞入队。
3. worker 每轮先检查停止信号和读队列，再等待写任务；读任务从索引批量克隆字符串，写任务修改环和索引。
4. 慢查询表构造行时调用 `getUnredactedQueries`。调用方可用闭包报告取消；读请求在队列满时让出执行权并重试。
5. `stop` 发送停止信号、join worker、清零计数并重建通道，使同一缓存对象可以重新启动。

## 数据与状态

store 预分配 `slowQueryCacheCapacity` 个槽，但只有实际写入的 `String` 和 key digest 计入 `memoryUsage`。增长阶段在条数或内存达到上限后冻结当前环长；后续只覆盖现有槽。覆盖前先计算新旧条目的内存差，超预算则保留原槽。重复 key 可以占多个槽，`locations` 始终指向最新副本；淘汰旧副本时只有索引仍指向该槽才删除映射。

## 依赖与调用关系

`pkg/executor/adapter.rs` 负责 adapter 路径的缓存资格判断；`pkg/session/runtime/dispatch.rs` 在 ConcreteSession 中用前端 AST 区分直接 SELECT 与 prepared EXECUTE，并完成最终入队；`pkg/executor/slow_query.rs` 与 `pkg/session/runtime/system_query.rs` 负责读取。`pkg/server/server.rs` 管理生产启动。诊断模式读取 `astersql_config::diagnosticmode`。

## 错误处理与边界

空 SQL、超预算单条 SQL、已停止 worker 和满写队列都只造成缓存 miss，不阻断查询或慢日志写出。读等待期间取消返回 `Cancelled`；通道断开返回 `WorkerStopped`。worker 对单个写任务使用 `catch_unwind`，避免一条异常任务终止服务循环。缓存绝不接收 prepared、TABLE、VALUES、集合操作、非 SELECT 或脱敏关闭时的 SQL。

## 并发与资源生命周期

生产者不直接修改环；唯一 worker 串行化读写，store 的 `Mutex` 也允许测试同步检查。生命周期状态由独立 `Mutex` 保护，`running` 防止重复线程。`Arc<AtomicUsize>` 只用于队列计数和测试观察，不决定数据正确性。进程级缓存由 `OnceLock` 持有至退出，worker 由 server 启动并在显式 `stop` 时 join。

## 与 Go 版本的对应关系

对应 Go commit `13377f0999bc8635d962953b12ea1088a98f159c` 的 `pkg/executor/slow_query_cache.go`：容量、内存上限、读写队列大小、读优先、非阻塞写、冻结环、重复 key 最新值、诊断模式和可取消读取均保持。Rust 用标准库同步通道和线程替代 goroutine/channel，用 `f64::to_bits` 实现可哈希查询时间。

## 扩展指南

调整键格式时必须同时修改慢日志解析 `updateSlowQueryKey`、session 生产键和缓存测试；调整容量或内存模型时覆盖增长、冻结、覆盖、重复 key 与超大 SQL。不要把缓存 miss 升级为查询错误，也不要在该模块持久化明文。新增测试继续放在独立 `slow_query_cache_test.rs`。
