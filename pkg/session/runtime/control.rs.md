# `pkg/session/runtime/control.rs` 逻辑说明

## 文件定位

DML 与统计辅助：为特殊的 session KV 表执行 INSERT/UPDATE/DELETE，同时把一般关系表操作转交相邻实现；收集谓词列、同步/异步直方图加载需求，处理 `ANALYZE` 列选择和 DML EXPLAIN 结果。

## 核心职责

物化视图执行会话所需的 `tidb_track_aggregate_memory_usage` 与 `tidb_enable_parallel_hashagg_spill` 经过规范系统变量校验写入会话缓存，使刷新和 DDL 内部会话能够捕获调用方显式值，而不是回退到默认值。

本文件把 `ConcreteSession` 的控制职责分成以下几组：

- 事务生命周期：开始显式/隐式事务，提交或回滚，提交前只读与 schema 校验，冲突检测/受限 SQL 重试，保存点恢复，锁释放及提交后统计、TTL 和临时表收尾。关键符号为 `begin_transaction`、`ensure_implicit_transaction`、`finish_transaction_with_retry`、`create_savepoint`、`rollback_to_savepoint`。
- 悲观锁与可观测性：在真实 TiKV 上调用 `Transaction::LockKeys`，在非 TiKV 运行时维护进程内兼容锁、等待队列、wait-for 图和死锁历史；同步 `RUNTIME_TXN_INFOS` 的 SQL digest、状态及 mem-buffer 计数。关键符号为 `acquire_row_lock_mode`、`release_all_row_locks`、`begin_txn_statement_observation`、`finish_txn_statement_observation`。
- 协议 prepared statement：解析并注册单条 SQL，解析字段元数据和参数标记，安全绑定 typed 参数，维护计划缓存代际和关闭时的全局配额。关键符号为 `describe_result_fields`、`prepare_protocol_statement`、`execute_protocol_statement`、`close_protocol_statement`。
- DML 与统计辅助：为特殊的 session KV 表执行 INSERT/UPDATE/DELETE，同时把一般关系表操作转交相邻实现；收集谓词列、同步/异步直方图加载需求，处理 `ANALYZE` 列选择和 DML EXPLAIN 结果。关键符号为 `apply_session_kv_mutations`、`execute_insert`、`execute_update`、`execute_delete`、`collect_predicate_columns_point`、`analyze_columns_info`。
- 时间戳与变量控制：解析 `SET` 表达式、读写用户/系统变量，维护事务隔离、stale read、全局开关、计划缓存失效和相关 Domain 状态。关键符号为 `select_variable`、`evaluate_set_expression`、`evaluate_stale_read_ts`、`execute_set`、`SetSessionSystemVar`。
- `execute_set` 通过既有变量写入路径设置 `tidb_enable_new_only_full_group_by_check`，值由布尔变量定义归一化。
- `execute_set` 按布尔系统变量规则处理 `tidb_allow_remove_auto_inc`，将归一化后的值写入当前会话。使用 `SET GLOBAL` 时返回 1228。
- `execute_set` 通过变量注册表校验 `tidb_shard_allocate_step`（含 `DEFAULT`）。会话写入供后续 INSERT 批次读取，全局写入发布到 Domain。`begin_transaction` 以开始时的会话步长重置分片剩余额度。
- 管理语句：维护资源组运行时映射及默认资源组持久化；执行当前具体运行时支持的用户、角色和授权变更，并拒绝必须进入完整 planner/executor ABI 的选项。关键符号为 `execute_create_resource_group`、`execute_alter_resource_group`、`execute_alter_user`、`execute_create_user`、`execute_grant_role`、`execute_revoke_role`、`execute_grant`、`execute_revoke`。
- 内存控制：为长数据、编译期和执行期建立 tracker/仲裁 guard，清理内存敏感计划缓存并保存测试可观测值。关键符号为 `ChargeBoundLongData`、`begin_compile_memory_arbitration`、`init_statement_memory_tracker`、`begin_statement_memory_arbitration`。

## 主要符号

四个 `tidb_mview_task_*` 在规范 SET 路径校验作用域和取值，写入 `mysql.global_variables` 后更新 Domain 和当前实例的调度器。

模块级资源组函数：

- `default_resource_group_background(options)`：把 AST 中的后台任务名称和利用率限制规范化为 `ResourceGroupBackgroundSettings`；没有有效选项时返回 `None`。
- `persist_default_resource_group_background(domain, background)`：通过 `kv::RunInNewTxn` 更新元数据键 `ResourceGroups/ResourceGroup:1`；不存在时构造默认资源组，存在时兼容带前导版本字节和直接 JSON 两种编码。
- `load_default_resource_group_background(domain)`：使用当前版本 snapshot 读取默认资源组并格式化为 `TASK_TYPES=...`、`UTILIZATION_LIMIT=...` 字符串，供 `runtime/system_query.rs` 的展示路径调用。

`ConcreteSession` 的事务/锁方法包括：`SnapCacheSizeForTest`、`TransactionIsPessimistic`、`TransactionIsolation`、`HeldRowLockCount`、`RuntimeLockWaitCount`、`RuntimeDeadlockHistoryCount`、`ClearRuntimeDeadlockHistory`、`SetPessimisticLockTTLForTest`、`ExpirePessimisticLocksForTest`、`end_expired_pessimistic_transaction`、`retriever_visible`、`transaction_visible`、`snapshots_differ_on_keys`、`transaction_mem_usage`、`acquire_row_lock_mode`、`acquire_row_lock`、`acquire_point_row_lock`、`acquire_row_locks`、`acquire_shared_row_locks`、`release_all_row_locks`、`transaction_schema_changed`、`finish_transaction`、`commit_ddl_transaction`、`finish_transaction_with_retry`、`begin_transaction`、`ensure_implicit_transaction`、`create_savepoint`、`release_savepoint`、`rollback_to_savepoint`。其中带 `ForTest` 的公开方法是观察或注入测试状态，不应作为生产 SQL 控制入口。

协议和会话入口包括：`domain`、`runtime_topology`、`SQLKiller`、`BeginProtocolResponse`、`FinishProtocolResponse`、`LastWriteSQLRespDurationForTest`、`describe_result_fields`、`prepare_protocol_statement`、`execute_protocol_statement`、`close_protocol_statement`、`SetInRestrictedSQL`、`ChargeBoundLongData`、`BoundLongDataMemorySnapshot`、`WithSessionVars`、`SetSessionSystemVar` 和 `AddSessionBinding`。其中 `execute_protocol_statement` 被 `pkg/server/runtime.rs` 与 `pkg/testkit/mockstore.rs` 直接调用，是本文件明确跨模块可见的协议执行入口。

DML/统计方法包括：`read_session_kv`、`apply_session_kv_mutations`、`execute_insert`、`execute_update`、`mysql_stats_histograms_sets_version_zero`、`execute_delete`、`explain_dml_record_set`、`collect_predicate_columns_point`、`collect_statement_predicate_stats`、`collect_expression_subquery_stats`、`collect_query_statement_predicate_stats`、`referenced_column_ids`、`prune_index_access_paths`、`collect_predicate_column_names`、`collect_select_predicate_column_names`、`collect_query_predicate_column_names` 和 `analyze_columns_info`。相邻 `runtime/query.rs`、`runtime/explain_select.rs` 调用谓词统计入口；`runtime/typed_dml_executor.rs`、`runtime/import_compression.rs` 调用 INSERT 入口。

变量、时间戳和管理方法包括：`select_variable`、`evaluate_set_expression`、`current_store_ts`、`validate_table_read_ts_after_last_commit`、`evaluate_stale_read_ts`、`execute_mem_arbitrator_set`、三个资源组执行方法、`persist_account_tls`、`execute_alter_user`、`execute_create_user`、`execute_grant_role`、`execute_revoke_role`、`execute_set_role`、`execute_set_default_role`、`execute_grant`、`execute_privilege_mutation`、`execute_drop_user`、`execute_revoke`、`resource_group_priority` 和 `execute_set`。`runtime/dispatch.rs` 根据 AST 类型调用这些 `pub(super)` 方法。

内存相关方法包括 `compiler_quota_at_executor_build_for_test`、`begin_compile_memory_arbitration`、`clear_memory_sensitive_plan_cache`、`init_statement_memory_tracker`、`begin_statement_memory_arbitration`，以及多个 tracker 测试观察器。它们连接 `astersql-util-memory` 的 tracker/仲裁器、`SQLKiller` 和 prepared plan cache。

## 执行流程

63ec01b244 的维护会话变量回归把八个已注册 TiFlash 线程/外部 join/group/sort 内存/每节点配额/spill ratio/细粒度 shuffle 设置接入既有 SET 验证与存储分支，避免 SET 成功却仍读取默认值。没有引入新变量或替代 registry；维护会话继续通过原 SessionInitGuard 复制、恢复这些实际值。

典型 SQL 控制流程如下：

1. `runtime/dispatch.rs` 在 statement 边界调用 `begin_txn_statement_observation`，刷新 digest、staleness 标记和 `RUNTIME_TXN_INFOS`；读请求还可通过 `refresh_session_stale_read_ts` 在每次语句开始重新计算负 staleness interval。
2. dispatch 按 AST 分派。`BEGIN` 进入 `begin_transaction`，DML 在 `autocommit=0` 下先进入 `ensure_implicit_transaction`，`SET` 进入 `execute_set`，资源组/账户/授权语句进入各自控制方法；普通关系 DML 再转交 `relational_*` 实现。
3. `begin_transaction` 处理只读与 AS OF 约束，必要时结束旧事务，创建带 StartTS/async commit/1PC/pessimistic/txn scope 选项的 KV transaction，固定起始 `InfoSchema`，并重置保存点、写集、冲突上下文、TTL 计数和 MDL 状态。
4. 悲观 DML/锁定读通过 `acquire_row_lock_mode` 获取锁。真实 TiKV 使用 `LockKeys`；本地存储使用 `RUNTIME_ROW_LOCKS` 的 holder、FIFO waiter 和 wait-for 图，实现共享/独占兼容、NOWAIT、超时、kill 中断和死锁牺牲者回滚。
5. DML 把变更写入当前事务；无活动事务的 session KV 路径自行 begin/commit。`collect_predicate_columns_point` 在规划点记录列使用，并依据同步加载等待值决定同步需求或异步队列。
6. `finish_transaction_with_retry` 先复查只读限制，再分离 KV 事务和会话事务状态。提交时在分离事务后立即把内存占用变化钩子替换为空回调，随后执行 schema 校验、延迟唯一/FK 校验、快照/epoch 冲突检测和 KV 终结。受限内部 SQL 在非 TiKV 冲突时可重放本次写集。DDL 专用 `commit_ddl_transaction` 关闭这种重放。
7. 无论成功失败都释放行锁和 MDL。成功提交后清理 `OnCommitDeleteRows` 临时表、推进进程内提交 epoch/`last_commit_ts`、刷新统计 delta 并上报 TTL 行计数。`finish_txn_statement_observation` 把事务恢复为 Idle 或从运行时信息表移除。

二进制协议路径单独从 `pkg/server/runtime.rs` 进入：`prepare_protocol_statement` 限制为单条语句、解析结果字段与参数数、占用全局 prepared 配额；`execute_protocol_statement` 按 token 位置绑定经过验证的 SQL literal，调用统一 `execute`，并维护计划缓存命中标记；`close_protocol_statement` 删除注册并归还配额。`BeginProtocolResponse`/`FinishProtocolResponse` 把慢日志最终写入延迟到网络响应完成之后，以补入真实 `WriteSQLRespTotal`。

`SET GLOBAL tidb_mview_refresh_hist_time` 与 `tidb_mlog_purge_hist_time` 通过物化视图全局变量写入路径校验并持久化，随后调用 Domain 的运行期设置。

## 数据与状态

本文件自身不拥有结构体定义，主要修改 `ConcreteSession` 的 `Rc`/`RefCell` 会话状态与相邻模块的全局注册表：

- `ConcreteSession` 与 `ConcreteSessionInner` 定义在 `runtime/session.rs`。`self.state` 保存活动 transaction、事务模式/隔离级别、stale timestamp、写键和关联表、保存点、prepared statement、用户变量、warnings、内存仲裁配置、计划缓存状态等；`self.session_vars` 保存规范 `SessionVars` 和 statement context。
- `RuntimeRowLockKey`、`RuntimeRowLockMode`、`RuntimeRowLockState`、`RuntimeTxnInfo`、`RUNTIME_ROW_LOCKS`、`RUNTIME_TXN_INFOS` 定义在 `runtime/transaction.rs`。会话用 `row_lock_owner` 关联 holder/waiter/事务信息；锁键同时参与提交冲突检测。
- `RUNTIME_DEADLOCK_HISTORY` 定义在 `runtime/system_query.rs`，为 `information_schema` 兼容路径保留有限死锁边；`RUNTIME_TOPOLOGIES` 位于 `runtime.rs`；资源组、提交 epoch、prepared 计数等其他运行时 map/atomic 也由 `runtime.rs` 或相邻模块装配后通过 `super::*` 引入。
- 保存点不是底层 KV 原生 savepoint：`create_savepoint` 扫描 transaction 可见键值形成 `BTreeMap` 快照，并保存当时持有锁、延迟约束错误和 TTL 计数；`rollback_to_savepoint` 通过 Set/Delete 恢复差异并释放保存点之后新增的进程内锁。
- prepared state 同时保存 SQL 文本、是否已规划、具名 prepared 缓存和缓存 generation；改变影响语义/计划的系统变量时，`execute_set` 会清空或标脏相应缓存。
- `execute_set` 根据布尔系统变量定义校验并保存会话的 `tidb_enable_vectorized_expression`。恢复默认值时使用注册表中的 ON，`SHOW SESSION VARIABLES` 可读出当前设置。
- `execute_set` 通过现有变量注册表校验并保存会话级 `tidb_opt_range_max_count`。该值随后用于大范围缺统计索引回表的候选比较，连接了 Go 提交 `79b6212296870c749a4c345dd22db232ccc6518e` 的 SQL 回归与 Rust 物理优化器。
- 资源组背景设置中的任务名会 trim、转小写、过滤空项；普通运行时资源组按 `runtime_domain_id` 隔离，避免多个 Domain 共享错误状态。

## 依赖与调用关系

上游调用关系经 RustCodeGraph 文件节点与 `rg` 交叉核对：索引显示 `control.rs` 被 38 个 Rust 文件使用。主链中，`runtime/dispatch.rs` 调用事务开始/结束、SET、DML、内存仲裁等方法；`runtime/query.rs` 与 `runtime/explain_select.rs` 调用谓词列收集；`runtime/dml.rs`、`runtime/scan_adapter_runtime.rs` 调用事务结束；`pkg/server/runtime.rs` 调用 `execute_protocol_statement`；`pkg/testkit/mockstore.rs` 同样通过 prepared 协议接口驱动测试。`runtime/system_query.rs` 调用 `load_default_resource_group_background` 展示默认资源组后台配置。

下游依赖按职责分层：

- 存储与事务：`astersql-kv` 的 `Storage`、`Transaction`、`Snapshot`、`Retriever`、`LockCtx`，以及 `astersql-meta` 的 `SnapshotReader` 和事务元数据键。
- catalog 与全局服务：`astersql-domain::Domain` 提供 `info_schema`、storage、statistics handle、全局变量和权限/后台工作负载接线；`astersql-infoschema` 与 schema validator 用于提交时版本检查。
- SQL 结构：`astersql-parser-ast` 提供所有语句/表达式节点；相邻 `dml_runtime`、`relational_*`、`planning` 和 `query` 模块承担计划或数据执行细节。
- 权限与管理：`astersql-privilege-privileges` 负责静态/动态权限验证和内存权限缓存，`astersql-executor::grant` 规范化账户 TLS 选项，受限 SQL mutation 更新 `mysql.*` 表。
- 资源/统计/内存：`astersql-resourcegroup`、`astersql-statistics-handle*`、`astersql-sessionctx-*`、`astersql-util-memory`、`astersql-util-sqlkiller` 分别承接资源组、统计加载、变量/StmtCtx、tracker/仲裁与取消信号。

`pkg/session/Cargo.toml` 声明 crate 名 `astersql-session`，`lib.rs` 为 crate 根，feature 仅有向 deploy/kernel crate 透传的 `nextgen`；`control.rs` 没有 feature gate。Cargo 的 `[package.metadata.porting] go-package = "pkg/session"` 表明其迁移边界对应 Go `pkg/session`，而不是单一 Go 文件。

## 错误处理与边界

所有可失败控制方法统一返回 `SessionResult<T>`，外部错误通过 `session_error("操作上下文", error)` 包装，语义错误使用 `SessionError::new` 保留 MySQL/TiDB 兼容文案和错误码。关键边界包括：

- 悲观锁区分 NOWAIT 3572、等待超时 1205、最大执行时间 3024、死锁 1213 和 kill 中断；检测到本地死锁时会先回滚牺牲事务，避免残留锁继续阻塞幸存者。
- 提交重新检查 restricted/super read-only，防止语句规划后管理员打开只读开关；schema 变更仅对实际写入或 locking read 涉及的表报 8028。真实 TiKV 的 MVCC/prewrite 为冲突权威，本地存储才补充 snapshot/epoch 检查。
- stale read 不能与冲突的 pending 模式组合，普通显式未来时间被拒绝；`tidb_bounded_staleness` 把 safe TS 限制在上下界。显式 stale/snapshot read 有意绕过 last-commit linearizability 检查。
- 保存点不存在时报 1305；特定悲观模式下关闭 in-place constraint check 时拒绝保存点。无活动 transaction 时创建保存点是空操作，而回滚到保存点要求活动 transaction。
- prepared SQL 必须恰好一条；未知 statement id、全局 prepared 配额耗尽、参数绑定失败会在执行前返回错误。参数只在 parser 识别的 marker 位置替换，字符串和注释中的问号不参与绑定。
- session KV UPDATE/DELETE 仅接受 `WHERE k = literal`；重复键、非 UTF-8 值和未知列显式报错。普通表 DML 不在这里简化执行，而是转交相邻关系实现。
- 用户/权限方法先检查 CREATE USER、UPDATE、SYSTEM_USER、RESTRICTED_USER_ADMIN 等权限，并对当前具体 ABI 不支持的认证、资源或双密码选项返回“需要完整 planner/executor session ABI”，不伪装成功。
- `execute_set` 先依据 sysvar metadata 验证 scope/只读性，再计算右值；各变量分支负责规范化、warning、Domain/atomic 更新和计划缓存失效。新增变量若只写 `SessionVars` 而漏掉本地镜像状态，可能造成读写语义分裂。

## 并发与资源生命周期

`ConcreteSession` 的大部分可变状态使用 `RefCell`，意味着它按单会话线程内串行访问设计；跨会话状态才使用 `Mutex`、`Condvar` 和 atomic。持锁等待每 10ms 最多唤醒一次，以便检查 deadline 和 `SQLKiller`。所有 poisoned mutex 均通过 `PoisonError::into_inner` 继续清理，避免锁表因一次 panic 永久不可用。

行锁生命周期从悲观事务/锁定语句获取开始，记录在会话 `held_row_locks` 和全局 holder map；commit、rollback、死锁牺牲、TTL 过期都会走 `release_all_row_locks` 并通知所有 waiter。真实 TiKV 分支仍把已获取键记入会话集合，以便事务边界统一清理，但等待与死锁事实由 TiKV lock manager 决定。

`finish_transaction_with_retry` 先把 transaction 从 `state` 中 `take` 出来，避免提交过程中会话仍表现为活动事务；局部 `ReleaseMDL` 的 `Drop` 保证函数任意退出路径清理 MDL。最小 commit TS failpoint 前会提前释放进程内行锁，注释明确用于 panic unwind 不泄漏 ownership。prepared statement 在注册时 reserve、close 时 release；若后续新增错误路径，必须保证已 reserve 的计数能被归还。

提交阶段的空回调覆盖 KV 提交和后端清理期间的 MemDB 占用变化。会话已有的取消信号保持原值，对应 Go 提交 `b127b9ab2b99cce1e020c299eeec175d7131f087` 在 `LazyTxn.Commit` 起始阶段做的保护。

statement memory tracker 作为 session root tracker 的子节点存在，由初始化/仲裁 guard 在语句结束时 detach、释放配额并保留峰值供测试读取；`ChargeBoundLongData` 在 Consume 前检查限额，避免无响应的 `COM_STMT_SEND_LONG_DATA` 触发 OOM action。协议慢日志可暂存到 `pending_protocol_slow_logs`，直到 `FinishProtocolResponse` 得到网络写耗时后才最终写出。

## 与 Go 版本的对应关系

MySQL 二进制协议在登记预处理语句前校验锁定读目标。`SetInMViewMaintenance` 供内部维护调用方标记会话，只有结合受限 SQL 模式才允许锁定读 MV 相关表。

SET 的既有 HintSystemVar 分支接收 MV 开关、精度与四个维护会话参数，使初始化复制取得实际会话覆盖值。

Go 路径使用完整 preprocess/plan builder/executor 和 `PlanCacheStmt`；Rust 路径解析规范 AST、推导字段、进行 token-aware literal 绑定后回到 `ConcreteSession::execute`。因此 Rust 行为覆盖当前具体 runtime 所需的协议语义，但不能据此宣称实现了 Go prepared pipeline 的全部 optimizer/executor 能力。

谓词统计方法对应 Go planner 的 `CollectPredicateColumnsPoint`、索引裁剪和 statistics sync-load 约定；Rust 注释明确处理 plan-cache hit 跳过收集、静态分区展开、同步/异步 histogram 请求和单列全扫描 issue 路径。

差异应视为明确边界：Rust 使用 `ConcreteSession` 专用状态和若干进程内兼容设施；遇到需要完整 ABI 的账户选项会拒绝，而不是做降级实现。

## 扩展指南

新增事务或锁行为时，优先修改 `begin_transaction`、`finish_transaction_with_retry`、`acquire_row_lock_mode` 及 `runtime/transaction.rs` 的状态定义，并同时覆盖真实 TiKV 与非 TiKV 分支。必须逐项检查成功、显式回滚、提交错误、deadlock、kill、timeout、panic/failpoint 和 schema changed 路径是否释放锁/MDL、清空保存点和更新 `RUNTIME_TXN_INFOS`。对应回归首先扩展 `pkg/session/runtime_pessimistic_test.rs`、`pkg/session/runtime/transaction_test.rs`、`pkg/session/runtime/scan_adapter_runtime_test.rs`；计划缓存相关事务语义扩展 `pkg/session/plan_cache_runtime_test.rs`。

新增 sysvar 时，先确认 `astersql-sessionctx-vardef`/`variable` 的名称、类型、scope、默认值和 validation，再决定 `execute_set` 是否还需同步 `state`、Domain、atomic、统计配置或 prepared cache。读取路径也要同步 `select_variable`。变量回归应放在现有独立测试，如 `pkg/session/test/variable/variable_test.rs`、`pkg/session/test/vars/vars_test.rs` 或 `pkg/session/runtime/ttl_sysvar_test.rs`，不要把测试嵌入生产文件。

新增协议 prepared 行为时，保持“只接受单 statement、marker 感知绑定、reserve/release 对称、缓存 generation 失效”四个不变量，并同步 `pkg/server/runtime.rs`、`pkg/testkit/mockstore.rs` 的调用契约。新增统计收集行为应从 `collect_statement_predicate_stats`/`collect_predicate_columns_point` 接入，避免在已裁剪索引上请求 histogram，同时覆盖 CTE、集合运算、表达式子查询和静态分区。

管理语句扩展不能只修改内存 cache：账户/权限修改需在 transaction 中持久化 `mysql.*` 后再更新 privilege handle，失败时回滚；资源组默认项需区分元数据持久化和当前 Domain 的 runtime map。兼容风险主要是错误码/文案、scope 与 warning；正确性风险主要是事务清理、权限绕过和 cache/持久化不一致；性能风险集中在保存点全量扫描、谓词列/索引遍历、提交前 snapshot 比较以及锁等待轮询。


## 2026-10-24 预处理语句身份承接

生产 prepare_protocol_statement 用连接方言解析并保存身份；execute_protocol_statement 在绑定前校验保存身份与不可变连接一致，再沿已有 self.execute 重解析。参数仍由共享内核 token-aware 绑定。

## PostgreSQL 转换的原文解析（2026-10-24）

describe_result_fields 在既有 AST/类型解析前使用所属会话的方言重解析原 SQL，避免 PostgreSQL :: 被默认 MySQL parser 拒绝后导致协议丢失整个 native_types 数组；结果类型计算逻辑保持原样。


## PostgreSQL 整数参数与转换优先级（2026-10-24）

execute_protocol_statement 仅在 PostgreSQL 连接中为负 Signed 参数的 SQL literal 添加括号，保留参数作为单个表达式的边界。否则 ?::int8 替换为 -9223372036854775808::int8 后会先转换越界正数，导致合法 i64::MIN 失败。结果类型仍由 Cast AST 推导，未按参数值猜测或覆盖结果元数据。独立 dispatch_test.rs 与 server/pg_extended_test.rs 的 pg_core_integer_result_metadata 回归覆盖重复绑定、精确值与协议字段一致性。

## 2026-10-25 PG scalar 01

准备时按参数源偏移与已定型OID16描述直接投影；保存OID16并在既有结构化参数绑定时生成BOOLEAN转换，NULL同样携带目标身份，继续核对实际执行描述。

### PostgreSQL限定布尔显式转换（任务3）

PG INSERT VALUES在生成写入副作用之前按目标布尔列和表达式类型拒绝未显式转换的整数，返回42804；MySQL既有赋值规则不变。

## PostgreSQL signed16（任务5）

OID21与既有bool参数一样在Prepare保留原生TypeShort，直接参数NULL和空结果无需依赖执行值定型。Bind后的现有token参数渲染用CAST(... AS INT2)保持目标身份，与正式SQL解析/求值共用严格内核。


## PostgreSQL float4 文本输入（任务16）

PG supplied OID700 在prepare保留TypeFloat，并按类型构造FLOAT4参数表达式；已验证浮点值作为安全数值字符串传递，以保留负零、NaN及Infinity，NULL也保留目标身份。

## PostgreSQL float8 文本参数（任务17）

PG OID701准备描述保留DOUBLE类型；已验证参数通过既有CAST(... AS DOUBLE)绑定，保留NULL、负零和特殊值，不增加语法或完整转换矩阵。

## 2026-10-26 文本族身份边界（任务21）

协议准备保留显式文本参数的身份；执行沿已有参数字面量绑定器加入类型化 CAST，避免 text/varchar/bpchar 在 NULL或空值中丢失身份。

## bytea 参数描述

PostgreSQL Prepare 的直接参数投影对 OID 17 使用 binary charset/collation 的 Blob FieldType，保持 Statement/Portal 描述为 17/-1/-1，不能退回 text。该分支仅作用于 PostgreSQL supplied OID，与 MySQL 无关。

## UUID显式转换局部接线

显式声明2950参数沿原标量参数入口保留UUID身份，绑定为真实UUID cast；已定型text/bytea仍携带原来源类型，不按外观推断。

## JSON显式转换与类型交接

声明OID114以TypePgJson描述并在绑定时包裹JSON CAST，保留NULL身份；与text/bytea声明分离。


## 2026-10-27 JSONB显式转换接线

声明OID3802的参数描述映射TypePgJsonb，绑定时沿既有SQL绑定器包裹JSONB CAST，NULL和重绑定均重新定型/校验；外部wire输入codec归后续任务。


## int4 数组共享求值与协议

1007 复用既有 typed 参数桥：Prepare 字段设置 Int4 数组身份，Execute 使用 CAST(参数字面量 AS INT4[])，使非空、空数组与 SQL NULL 的结果身份连续。


## text 数组逐族接入（任务25）

prepared参数白名单和字段定型沿既有1007路径增加1009→Element::Text；typed NULL与重绑定保留数组身份，执行literal包装为TEXT[]。pg_array_test中的pg05_array_text测试覆盖共享协议入口及值/NULL。


## bool 数组逐族接入（任务26）

OID1000加入已有prepared参数声明与投影类型分派；直接参数沿既有literal binder包裹CAST(... AS BOOL[])，NULL和非NULL均保留1000身份。

## 2026-10-27 int2数组局部接线

声明参数、typed NULL及prepared literal binder保留1005并还原INT2[]。

行为与验证见 `docs/postgresql-pg05-array-int2-evidence.md`；不开放完整跨族cast、存储或数组运算。


## 2026-10-27 int8数组局部接线

现有prepared参数声明、字段身份和参数literal binder注册1016；通过INT8[]显式目标持续保留数组身份与typed NULL。只补现有入口，不新增求值器或子系统。

行为与验证见 `docs/postgresql-pg05-array-int8-evidence.md`；不新增完整跨族cast、存储或数组运算。


## 任务29 bytea数组局部接线

普通prepared声明参数白名单注册1001，FieldType保留Bytea元素身份，参数literal binder包装CAST(... AS BYTEA[])，含typed NULL及重复绑定。


## numeric数组开放（任务30）

OID1700/1231定型、typed NULL、prepared声明与绑定接入已有共享执行；参数字面量用NUMERIC/NUMERIC[] cast恢复身份。

当前精确18.6差分与验证记录见 `docs/postgresql-pg05-array-numeric-evidence.md`；只承诺记录范围。


## float4数组与原始binary32位型（任务31）

OID1021在Prepare/typed NULL/参数推断及重绑定中保留身份；float4位型先绑定安全的CAST(NULL AS ...)占位符，再按绑定后的AST offset私有恢复原始ValueDatum。执行后无论成功失败恢复原状态，公开SQL没有内部特殊字符串入口。

验证与兼容性范围见 `docs/postgresql-pg05-array-float4-evidence.md`；测试位于对应独立测试文件，生产文件不嵌入单元测试。


## float8数组与binary64位型（任务32）

OID1022参数约束/typed NULL与私有Float8Bits/Float8Array AST绑定复用批次31生命周期；公开SQL仅安全CAST(NULL AS FLOAT8/ FLOAT8[])占位。

行为证据与本机验证限制见 `docs/postgresql-pg05-array-float8-evidence.md`；测试保持在同目录独立测试文件。

## 2026-10-28 varchar数组局部接线

prepared参数/typed NULL识别1015，恢复独立数组FieldType；参数替换沿既有安全literal桥加VARCHAR[]类型，保留形状/下界。独立测试见同目录既有测试文件及server的pg05_array_varchar前缀；真实18.6证据见`docs/postgresql-pg05-array-varchar-evidence.md`。

## 2026-10-28 bpchar数组局部接线

本文件在既有数组消费者中注册Bpchar元素1042/数组1014身份，保留字符长度typmod、shape/lower及两层NULL。标量转换复用pg_text_cast，按字符截断并补U+0020，不复制标量实现。独立测试见对应测试文件的pg05_array_bpchar前缀；18.6差分及限制见`docs/postgresql-pg05-array-bpchar-evidence.md`。

Bpchar构造器共同长度由constructor_field_type逐叶检查：同长度标量及typed NULL保留长度，未定型NULL、无长度或不同长度使typmod为-1；普通查询和prepared描述使用同一规则。


## date数组逐族接入（任务35）

prepared参数1182、typed NULL和重绑定沿既有field_type与DATE[]包装保持Date身份，不引入新执行器。独立pg05_array_date测试及18.6差分证据见docs/postgresql-pg05-array-date-evidence.md。


## 任务36：time数组

声明1183参数、typed NULL和重绑定保持Time数组身份；沿既有参数替换消费者生成TIME[]。 独立pg05_array_time测试与18.6差分见docs/postgresql-pg05-array-time-evidence.md。

## timestamp数组接线（任务37）

1115声明参数、typed NULL、占位替换及ARRAY参数重绑定保留timestamp身份。 独立行为与18.6差分证据见 `docs/postgresql-pg05-array-timestamp-evidence.md`。


## 2026-10-28 timestamptz数组（任务38）

1185注册声明参数、typed NULL及重绑定，使用TIMESTAMPTZ[]恢复类型身份。 验证见 `docs/postgresql-pg05-array-timestamptz-evidence.md`；跨族转换、数组运算及持久化不在本任务范围。

## 任务39：interval数组必要接线

数组声明参数允许1187，通过pg_array::field_type保存Interval身份；预处理参数重绑定恢复INTERVAL[] cast，NULL参数仍保留同族身份。

## UUID 数组接线（任务40）

prepared声明2951参数和typed NULL映射到Uuid数组FieldType，现有绑定桥维持身份及重绑定。


## PostgreSQL json 数组（任务41）

注册元素114/数组199，复用PgJson保留原文；此文件承担规范载体、类型身份或既有消费者分派的局部接线，不扩展标量算法。独立pg05_array_json测试及18.6四方向差分见docs/postgresql-pg05-array-json-evidence.md。


## PostgreSQL jsonb 数组（任务42）

声明3807参数及typed NULL定型，绑定时沿既有SQL_LITERAL与CAST AS JSONB[]保留本族身份。 独立pg05_array_jsonb测试和18.6四方向原始证据见docs/postgresql-pg05-array-jsonb-evidence.md。

## Task 42: typed text to bytea

INSERT VALUES, INSERT SELECT and UPDATE preparation reject typed text assignment to bytea with 42804. Only explicit casts enter the bytea input function; source text identity is preserved.


### f137844d4f 读时间戳迁移增量

来源 f137844d4ff6fb8dc5cfa6963c23778ab15681db 的必要局部接线：读时间戳与 snapshot 的 datetime 解析调用 migration::parse_session_read_datetime，使用当前会话时区而非进程时区，保证同一 SET SESSION_STATES 内先恢复时区即生效。三个字符集/排序规则及隔离级别依赖开关通过原规范变量 setter 保留重置副作用；数字 snapshot、既有事务和一次性读消费仍使用原运行时。

同一增量在 tidb_snapshot 的真实 SET 完成后保留规范变量缓存中的原始字符串，使有效 TSO 未因时区变化而改变解释时，SHOW SESSION_STATES 可保留客户端 datetime 拼写；缓存不负责实际历史读取或一次性消费。

## 来源 66d0e9e835392746f646a8d591b8908c7eec7fb1 的局部对齐

execute_grant 先解析永久元数据并复用 executor 白名单校验；规范表名只解析一次，临时表不覆盖目标。物化对象 ALL 只展开五种安全表权限，Column_priv 不由 ALL 引入 SELECT/INSERT/UPDATE/REFERENCES。原权限事务和缓存更新流程保持。此为 Go grant.go 的真实局部接线。

`execute_revoke_role` 为共享原生角色图的局部反向操作：仅内部会话或未切换角色的bootstrap管理员可调用，先验证全部角色及账户存在，再移除授予边和对应默认角色并一次merge发布。它复用现有GRANT的角色图；任务10进一步将native GRANT/REVOKE的mysql.role_edges行与旧PG选项失效处理放入同一事务，提交后发布缓存。GRANT也先验证全请求身份与管理员权限。DROP USER在原账户删除事务中移除两端成员行，避免重建身份后复活旧边。PG SET ROLE每次读取当前图，所以撤销后再次切换会被拒绝。


任务10的INHERIT消费者位于`pg_database.rs::pg_inherited_privileges/pg_declared_inherited_roles`及`pg_schema.rs`。它们在查询局部的原生权限视图过滤显式INHERIT FALSE，并把显式INHERIT TRUE成员闭包加入namespace有效身份；不修改原生会话活动角色，也不把未知legacy选项变成PG默认值。标准view/table/column目录可见性继续复用现有owner及RequestVerification流程，避免新增的PG边绕过其INHERIT限制。

## 2026-11-07 正式函数解析接线

协议Parse/Describe沿原解析器并提供当前数据库/连接正式登记名，支持真实零参数扩展，保留未知函数拒绝和不执行回调的元数据分析。

namespace 事务写入以 `pg_namespace_dirty` 标记进入已有提交/回滚路径；结束尝试取走并清空标记，namespace 锁与 canonical writer 锁只覆盖提交阶段，避免与隐式 namespace 写入交错通过 mock-store 冲突检查。映射和分配器写键沿既有 transaction_write_keys 校验，发生冲突不得重放用户事务的旧映射。

namespace 元数据没有使用普通行锁，故即使会话默认是悲观事务，也必须比较其元数据写键的新旧快照与提交 epoch。namespace 冲突返回 PG 40001，调用者以新事务重读并重试；restricted SQL 也不允许重放旧 namespace 映射。


## PG 活跃事务与锁探针

PG 事务结束后撤销活跃 XID；提交前验证登记仍有效，失去登记时执行回滚并报告错误。KV 结束失败但事务仍存在时不提前删除登记。

## MySQL 协议的 TiFlash 回退作用域

进入回退时在执行线程保存有效隔离引擎覆盖和旧计划路径的引擎设置，临时移除 TiFlash。退出时恢复两种状态。诊断更新保留解析警告，并按文本或预处理连接给出的时序写入错误级别的超时告警。`SET tidb_allow_fallback_to_tikv` 经过会话变量校验。

## MySQL 时区生成列索引

MySQL SET 复用时间转换入口求值带参数的 `UNIX_TIMESTAMP`，保留时区和小数秒。会话级慢速索引检查开关和事务断言级别由当前连接持有。
