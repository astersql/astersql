# `pkg/ddl/backfilling_txn_executor.rs`

对应源码：[`backfilling_txn_executor.rs`](./backfilling_txn_executor.rs)。

## 文件定位

本文件管理事务回填执行器的槽位、任务和结果，也提供重组扫描上下文、会话设置和 ingest 并发估算。

## 核心职责

- `new_default_reorg_dist_sql_context` 为单遍 DDL 重组扫描创建 DistSQL 上下文，强制 `NotFillCache = true`，避免一次性全表/索引扫描挤占前台查询的 TiKV block cache；同时打开 chunk RPC，并用同一 `WarnAppenderRef` 构建 warning handler 与 error context。
- `new_reorg_dist_sql_context_with_reorg_meta` 在默认上下文上补入持久化 `DDLReorgMeta.ResourceGroupName`，使请求归属相应资源组。当前 Rust 版本没有移植 Go 构造器设置时区、SQL mode 错误级别、KV client、内存追踪器等完整逻辑。
- `ReorgMeta` 和 `SessionContext::{initialize_for_reorganization, restore}` 描述并实现一组简化的“保存旧会话状态—应用回填参数—整体恢复”流程，其中 batch size 被规范为至少 1。
- `TxnBackfillExecutor` 管理 worker 槽位和共享的任务、结果队列。调用方为每个领取的槽位提供 `Backfiller` 并驱动 worker 循环。
- `expected_ingest_worker_count` 按 CPU/并发度、平均行宽和 global sort 开关估算 ingest 读写阶段并发；该函数被 DDL read-index 执行器和 session modify-column pipeline 的启动/动态调节路径实际调用。
- `TaskIdAllocator` 从 0 开始单调分配 `usize` ID；`backfilling_operators.rs` 用它为按键范围切分出的扫描任务编号，从而维持任务身份和结果归并依据。

## 主要符号

- `pub fn new_default_reorg_dist_sql_context(warn_handler: WarnAppenderRef) -> DistSQLContext<'static>`：基于 `DistSQLContext::default()` 覆盖 warning、chunk RPC、cache 和 error context 字段。`WarnHandler` 使用一次 `Arc` clone，`ErrCtx` 消费原引用。
- `pub fn new_reorg_dist_sql_context_with_reorg_meta(reorg_meta: &DDLReorgMeta, warn_handler: WarnAppenderRef) -> DistSQLContext<'static>`：复用默认构造器，仅进一步复制 `ResourceGroupName`。
- `pub const MAX_BACKFILL_WORKER_SIZE: usize = 16`：txn worker 槽位及“缺少行宽统计”分支的 reader/writer 上限；它不限制有行宽统计时的 ingest reader 数，也不限制 global sort 分支。
- `pub struct ReorgMeta`：持有 `concurrency`、`batch_size`、`max_write_speed`、strict mode、时区、资源组和云存储开关。默认值是并发 1、批量 256、不限速、非 strict、UTC、空资源组、不开云存储。当前文件只消费其中 strict mode、时区、资源组和 batch size；其余字段是供外围流程表达配置的状态。
- `pub struct SessionContext` / `pub struct SessionSnapshot(SessionContext)`：前者是四字段的简化回填会话状态，后者封装修改前的完整 clone；快照内部字段私有，恢复只能通过 `restore` 完成。
- `pub struct WorkerSlot { pub id, pub worker_type }`：逻辑 worker 描述。扩容时 ID 取当前 `workers.len()`，因此连续增长；缩容后再次扩容会复用尾部 ID。
- `pub enum ExecutorError { Closed, InvalidConcurrency }`：执行器本地的、无附加上下文的可比较错误。`Closed` 只由任务/结果入队返回，`InvalidConcurrency` 只由 `setup_workers(0)` 返回。
- `TxnBackfillExecutor::take_worker` 为指定槽位发放一次性的 worker 所有权。`BackfillWorker::run` 领取、执行区间并发布结果。`BackfillResults::recv` 可在另一线程等待结果或队列关闭。
- `pub fn expected_ingest_worker_count(concurrency, average_row_size, global_sort) -> (usize, usize)`：返回 `(reader, writer)`。非 global sort 且有统计时，reader 比例按 `<=200 / <=500 / <=1000 / <=3000 / >3000` 字节映射为 `0.5 / 1 / 2 / 4 / 8`，writer 为至少 1 的原并发度。
- `pub struct TaskIdAllocator`：私有 `next_id` 记录下一个 ID；`new` 等价于默认值 0，`alloc` 先返回当前值再自增。

## 执行流程

1. 创建重组扫描上下文时，调用方传入 warning appender；默认构造器设置 `EnableChunkRPC`、`NotFillCache` 和 `ErrCtx`。若有持久化 job metadata，再由 `new_reorg_dist_sql_context_with_reorg_meta` 把资源组名覆盖到上下文。
2. 简化会话切换时，`initialize_for_reorganization` 先 clone 整个旧 `SessionContext`，再写入 `ReorgMeta` 的 strict mode、时区和资源组，并执行 `meta.batch_size.max(1)`。调用方持有返回的 `SessionSnapshot`，在回填结束路径调用 `restore` 原子式覆盖四个字段。
3. `setup_workers(n)` 拒绝零并发并将上限设为 16。缩容标记并移除尾部槽位，扩容按连续 ID 注册新槽位。复用的 ID 获得独立的退役状态。
4. `send_task` 将区间加入 FIFO 队列。worker 在领取前检查退役状态，领取后用执行器级取消信号跑完区间并将结果加入队列。调用方可以用 `result` 非阻塞读取，也可以用 `results().recv()` 等待。
5. `close(false)` 停止接收新任务，允许运行中的 worker 排空队列，等待 worker 退出后关闭结果流。`close(true)` 先取消正在执行的区间和等待发送的 worker，清空队列，再等待退出。重复关闭直接返回。
6. ingest 路径在流水线启动或资源调节时调用 `expected_ingest_worker_count`。global sort 直接返回 `(concurrency, concurrency)`；无平均行宽时两侧按约半数分配并各自钳制到 1..=16；有统计时 reader 按行宽比例计算而 writer 保持至少 1。`pkg/ddl/backfilling_read_index.rs::run_subtask/resource_modified` 和 `pkg/session/runtime/modify_column_pipeline.rs::Pipeline::start/tune` 随后把结果写入各自流水线状态或 worker pool。
7. ADD INDEX 算子通过 `TableScanTaskSource::generate_tasks` 接收 `TaskIdAllocator`。同步 `run_add_index_pipeline` 和异步 `execute_add_index_pipeline` 都创建新 allocator，使一次流水线生成的任务从 0 连续编号。

## 数据与状态

`TxnBackfillExecutor` 的状态驻留内存。任务队列元素包含物理表 ID、job ID、左闭右开键范围、任务 ID 和事务优先级。结果队列元素包含推进键、扫描和写入计数、警告汇总及可选错误字符串。两条队列都按插入次序读取。

槽位保存领取记录和独立的退役状态，执行器共享队列、运行计数和取消信号。`adjust_worker_size(0)` 退役所有槽位，`setup_workers(0)` 返回参数错误。

`SessionSnapshot` 通过拥有一份 clone 来隔离恢复值，恢复时移动快照，无共享可变状态。`ReorgMeta.concurrency`、`max_write_speed`、`use_cloud_storage` 在本文件的会话初始化中不生效；不能仅因字段存在就推断这里执行了限速、并发调度或 global sort。

`TaskIdAllocator` 使用普通 `usize` 加一。它适用于单线程、单流水线内由可变借用串行分配；源码未处理整数溢出，也没有跨进程稳定性。任务 ID 的持久性若有需要，必须由上层任务元数据承担。

## 依赖与调用关系

执行器使用标准库的 `VecDeque`、`Mutex`、`Condvar` 和原子状态。区间循环及回填类型来自同 crate 的 `backfilling`。扫描上下文依赖 `astersql-distsql-context` 和 `astersql-meta-model`。

已核实的上游调用关系如下：

- `pkg/ddl/backfilling_read_index.rs::run_subtask` 在建立 read-index pipeline 时调用 `expected_ingest_worker_count`，`resource_modified` 在资源变化时再次调用并更新已有 pipeline。
- `pkg/session/runtime/modify_column_pipeline.rs::Pipeline::start` 用该函数决定实际 `ddl-table-scan` 和 `ddl-index-ingest` worker pool 的初始大小，`Pipeline::tune` 用同一规则在线调节。
- `pkg/ddl/backfilling_operators.rs::TableScanTaskSource::generate_tasks` 在生成任务时调用 `TaskIdAllocator::alloc`；同步和异步 ADD INDEX 流水线入口分别创建 allocator。
- `pkg/ddl/lib.rs` 公开本模块；`backfilling_txn_executor_test.rs` 直接覆盖 DistSQL context、worker 配比、槽位调节、会话恢复和 ID 分配。

事务回填 worker 经公开执行器入口运行并由 `backfilling_txn_executor_test.rs` 验证。SQL DDL 的持久化事务回填在 `job_worker.rs` 有独立入口。

## 错误处理与边界

`setup_workers(0)` 返回 `ExecutorError::InvalidConcurrency`，而大于 16 的值静默截断到 16。动态 `adjust_worker_size` 不返回错误，零表示停掉所有逻辑 worker。任务或结果在关闭后入队返回 `ExecutorError::Closed`，不会改变队列；读取空队列返回 `None`，不区分“暂时为空”和“已关闭且耗尽”。

业务错误保存在原任务 ID 的 `BackfillResult.error` 中。批次 panic 转为错误结果，并结束该 worker 循环。worker 发布结果时最多缓冲 128 项，满时等待消费者或强制关闭。正常关闭时调用方应继续消费结果；无 worker 领取的任务仍可由 `take_task` 读取。

worker 配比边界与 Go 一致地保留 global sort 的零并发 `(0, 0)`；调用方通常在进入函数前用 `max(1)` 规范 CPU，但辅助函数本身不替调用方修正。非 global sort 且无统计时，零并发会因 clamp 产生 reader 1、writer 2；有统计时会产生至少 `(1, 1)`。有统计的大行会令 reader 达到 `concurrency * 8`，不受 16 上限约束，调用方必须评估资源规模和 `usize`/到 `i32` 转换风险。

context 构造函数没有返回 `Result`，因为当前仅执行 clone/default/字段覆盖；与 Go 版本不同，它不解析时区，因此也不会在这里暴露非法时区错误。`SessionContext::initialize_for_reorganization` 同样不验证时区名称、资源组存在性或批量上限。

## 并发与资源生命周期

执行器由单一所有者调整槽位。worker 和消费者共享队列锁及条件变量。缩容标记与取任务使用同一把锁，退役 worker 完成当前区间并发布结果后退出。执行器等待所有已运行的 worker，包括已移除的槽位。调用方拥有线程句柄及回填器的事务资源。

实际 ingest 并发发生在调用者中：`modify_column_pipeline::Pipeline` 用 `WorkerPool`、有界 channel、原子停止标记和 mutex 管理读写阶段；`backfilling_read_index` 保存 pipeline running/closed 状态。`expected_ingest_worker_count` 只是纯计算规则，不拥有这些资源。

`WarnAppenderRef` 在 DistSQL context 中通过引用计数 clone 共享；context 的 `'static` 生命周期来自其拥有/共享的字段，而非借用调用栈数据。`SessionSnapshot` 和队列元素则通过所有权移动自然释放。

## 与 Go 版本的对应关系

Go 对照文件是 `pkg/ddl/backfilling_txn_executor.go`，Rust 类型/函数沿用其命名与部分规则，但移植覆盖度不同：

- `maxBackfillWorkerSize = 16` 对应 `MAX_BACKFILL_WORKER_SIZE`；`expectedIngestWorkerCnt` 的 global sort、未知行宽默认值以及五档行宽比例被逐项保留。Rust 独立测试复用了 Go 测试的十组表格用例，并额外固定 global sort 零并发及“大行 reader 不截断”的语义。
- Go `newDefaultReorgDistSQLCtx` 设置 KV client、限速动作、killer、内存/CPU/runtime stats、UTC、TiFlash 默认值等完整请求上下文；Rust 默认构造器只显式设置 warning、chunk RPC、`NotFillCache` 和 `ErrCtx`。Go `newReorgDistSQLCtxWithReorgMeta` 还解析 location、按 SQL mode 设置错误级别且可失败；Rust 只复制资源组名。这是当前功能差异，不应描述为等价移植。
- Go `initSessCtx/restoreSessCtx` 操作真实 `sessionctx.Context`，保存并恢复 row encoder、SQL mode、除法精度、时区、type/error flags 和资源组；Rust `SessionContext` 是四字段模型，额外保存 batch size，但未连接真实 session。这同样是简化边界。
- Go 提交 `4fb7a0cda191e6a47721c1fd3ed1ee5e5d88cf95` 为 worker 引入独立的工作和结果上下文。Rust 用槽位退役信号控制取任务，用执行器级信号控制区间执行和结果发送。两端都在强制关闭时先取消结果再等待 worker。
- Go 构造并启动五类回填器，Rust 由调用方按槽位类型传入实现。Go `sendTask` 在有界通道满时等待任务被领取或取消，Rust 保留原有任务队列入队接口并检查输入关闭状态。

Go 的 session-context 测试还验证 SQL mode/location 等完整上下文行为，但这些字段并未全部进入当前 Rust 模型。

## 扩展指南

若只是调整 ingest 并发策略，应修改 `expected_ingest_worker_count`，同步更新独立的 `pkg/ddl/backfilling_txn_executor_test.rs::test_expected_ingest_worker_count`，并检查两个生产消费者：read-index 的启动/资源变化，以及 modify-column pipeline 的启动/tune。特别关注 global sort 零值、未知统计、阈值边界 200/500/1000/3000、大并发乘法和到 worker pool 参数类型的转换；配比增加会直接影响 CPU、内存和 goroutine/thread 数。

若补全 DistSQL context，应以 Go 的 `newDefaultReorgDistSQLCtx/newReorgDistSQLCtxWithReorgMeta` 为逐字段依据，将时区解析和 SQL-mode error levels 的失败显式纳入返回类型，并扩展 `reorg_dist_sql_contexts_do_not_fill_tikv_block_cache` 或新增同目录独立测试。无论增加哪些字段，`NotFillCache = true` 是前台负载隔离不变量。

接入新的回填器时，调用方负责构造事务与会话、消费结果和保存 checkpoint。需要及时中断的批次应实现 `backfill_data_with_cancel`。生命周期测试放在独立的 `backfilling_txn_executor_test.rs`。

若扩展任务编号，先确认 ID 是否仅作单次流水线内排序。需要跨重启或多生产者分配时，不应给当前 `usize` allocator 简单加锁后冒充持久化 ID，而应由 job/subtask metadata 提供稳定标识，并同步 `TableScanTaskSource::generate_tasks` 的契约与测试。

兼容性风险集中在三处：改变 worker 公式会改变资源占用和吞吐；改变非强制关闭的队列保留语义会影响排空；改变 ID 起点/连续性会影响结果关联。性能改动应保留 Go 规则，除非有明确的跨语言差异决策和基准证据。
