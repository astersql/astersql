# `pkg/session/runtime/session.rs` 逻辑说明

## 文件定位

定义生产会话和协议边界：`ConcreteSession`、`ConcreteProtocolState`、`ConcretePreparedArgument`、`ConcreteResultField` 与 `ConcreteRecordSet` 为服务器适配层提供连接状态、参数字面量化、列元数据和逐行消费接口。

## 核心职责

`RuntimeTimeZone::parse` 接受 IANA 名称、`SYSTEM` 与 MySQL 固定偏移 `+/-HH:MM[:SS]`；秒字段参与总偏移边界校验，保证物化视图定义时区的秒级偏移可以写入内部会话。

- 定义会话拥有的可变状态：`SessionState` 汇集事务、临时表、MDL、预编译语句、计划缓存观测、告警、慢日志、统计增量、stale read、优化器开关及协议结果等状态；`ConcreteSessionInner` 汇集共享 `Domain`、`SessionVars`、内存 tracker、`SQLKiller`、会话 binding、连接身份和语句级 RU/CTE 状态。
- 定义生产会话和协议边界：`ConcreteSession`、`ConcreteProtocolState`、`ConcretePreparedArgument`、`ConcreteResultField` 与 `ConcreteRecordSet` 为服务器适配层提供连接状态、参数字面量化、列元数据和逐行消费接口。
- 建立并启动规范 `Domain`：`CanonicalSessionFactory` 从 TiKV store 初始化 Domain、跨 keyspace 工厂、server-info、DDL owner、TTL/MV 后台任务和外部 workload manager，再为连接创建相互隔离的会话。
- 执行 bootstrap/upgrade：`BootstrapCanonicalDomain` 创建系统库表、回填系统变量和 root 权限、执行版本升级，并写入完成版本；NextGen 还通过 KV metadata 直接创建保留 schema/table。
- 提供真实 KV 支撑的测试入口：`CreateAnalyzeSession` 和 `ConcreteTestRuntime` 使用事务型 mock store，避免把测试退化为固定 SQL 响应桩。

## 主要符号

- `SessionState::row_id_shard_generator` 按 KV 事务 StartTS 识别分片步长重置边界。生成器由会话持有，跨事务保留取样序列，会话结束时释放。显式和隐式事务在 `begin_transaction` 确定步长，autocommit `INSERT` 在首次分片分配时确定步长。
- `ConcreteSession::row_id_shard_step` 从规范变量缓存读取步长。`allocate_row_id_shard` 为一批隐式行号从当前事务消耗一个共享分片。
- `ValidateDiagnosticBootstrap`：只读检查 KV bootstrap version 为正、SQL bootstrapped 标志为 True，且 `mysql.tidb` 版本存在并与 KV 一致；返回实际版本，不要求升级到当前版本。
- `load_diagnostic_metadata_readers`：扫描既有权限表与 `mysql.bind_info`，向共享权限/绑定缓存装载查询所需状态。
- `CanonicalBootstrapVariableRuntime::add_analyze_options_ndv_rate`：执行 `ALTER TABLE mysql.analyze_options ADD COLUMN IF NOT EXISTS ndv_rate DOUBLE NOT NULL DEFAULT -1`，由正常升级链调用。

- `RuntimeTimeZone::parse`：接受 `SYSTEM`、IANA 时区和 `[-12:59,+14:00]` 的定长偏移；返回 `None` 表示非法输入。
- `SessionWarning`：保存 MySQL 告警级别、错误码和消息；`from_error` 沿 error source 链保留 AsterSQL 错误码及全局变量错误码，否则退回通用 1105。
- `SessionState` / `NamedPreparedStatement`：前者是执行路径的会话可变事实源，后者保存 text protocol PREPARE 的 SQL、数据库、计划版本、参数形状和事务上下文缓存信息。`SessionState::default` 给出兼容默认值，例如当前库 `test`、autocommit 开启、隔离级别 `REPEATABLE-READ`、leader read、动态分区裁剪及内建 schema 集合。
- `ConcreteSession` / `ConcreteSessionInner`：外层用 `Rc` 共享同一连接会话的内部状态，并通过 `Deref` 暴露内部能力；`DerefMut` 只允许唯一 `Rc` 所有者。`ConcreteSession::new` 初始化 `SessionVars`、状态、MDL、计划缓存、内存 tracker、killer 和唯一 row-lock owner，随后加载持久化全局变量。
- `CanonicalSessionFactory`：`from_tikv_store[_with_server_info_options]` 是生产构造器，`from_crossks_tikv_store` 是目标 keyspace 构造器，`from_storage_for_test` 仅在测试编译，`create_session` 在共享 Domain 上创建独立会话。
- `ConcreteRecordSet`：拥有列名、可选结果字段和缓冲行；`next_row` 延迟触发 store-read 边界并检查 kill 信号，`close` 清空行并使后续读取失败。
- `SplitSQLStatements`：先用规范 parser 校验完整 SQL，再以和会话执行相同的引号/注释感知逻辑切分多语句；其调用者包括 `pkg/server/runtime.rs::execute_query` 和 `execute_query_streaming`。
- `BootstrapCanonicalDomain` / `CreateAnalyzeSession`：分别负责现有 Domain 的系统元数据引导，以及创建 mock KV Domain 后复用同一引导流程。
- `ConcreteTestRuntime<S, F>`、`RuntimeStore<S>`、`RuntimeDomain`：实现 testkit 的 `TestRuntime`、`TestStore`、`TestDomain` 抽象，显式约束 store 只能 bootstrap 一次、session 必须在 Domain 就绪后创建。
- `AddRecordWithoutAutoIDRebaseForTest`、`CreateDanglingIndexForTest`：面向 Go 回归语义的窄测试桥，分别绕过 auto-ID rebase 写入完整行、仅写二级索引键。

## 执行流程

63ec01b244 的旧提交快照回归要求 cutover 后仍按历史表 ID 读取 MV。`runtime_stats_table` 在显式 snapshot_read_ts 下复用 Domain.snapshot_info_schema 解析表名；没有显式快照的查询沿用当前 catalog，PostgreSQL 标识符解析仍由 snapshot_table 的既有方言分支处理。

`from_tikv_store_with_server_info_options` 建立 storage factory 后，若 diagnostic mode 开启，调用 `diagnostic::bootstrap_session_impl_diagnostic` 并提前返回，绕过后续正常启动分支。诊断入口先验证已有 bootstrap，再加载只读 metadata readers；这里不能沿用正常 bootstrap/upgrade 会创建、升级并写回系统表的描述。

reader 在未配置 `skip_grant_table` 时逐表解码 user/global_priv/global_grants/db/tables_priv/columns_priv/default_roles/role_edges，排序 user 后合入权限 handle。绑定读取跳过 deleted 项，要求 original SQL 恰有一条语句，恢复默认库并在缺失 SQL digest 时计算 digest，逐项 upsert 全局绑定，最后 `sync_global_bindings`。

常规（非诊断）生产启动流程如下：

1. `cmd/tidb-server/main.rs` 从注册 store 取得 `TikvStore`，调用 `CanonicalSessionFactory::from_tikv_store`；本地 mock 模式则调用 `CreateAnalyzeSession`。
2. `from_tikv_store_with_server_info_options` 读取 keyspace、PD/etcd/TLS 信息并调用 `from_storage` 完成 `Domain::new` 与 `Domain::init`。若有真实 etcd，它注册 server-info、准备 DDL owner/运行时并获取需要的 bootstrap upgrade 分布式锁；NextGen 同时安装跨 keyspace session factory。
3. 非诊断启动的工厂调用 `BootstrapCanonicalDomain`。该函数判断 bootstrap 状态和版本，创建 `mysql`/`sys`/`test` 及系统表，运行版本升级、写入 `mysql.global_variables` 与 `mysql.tidb`，创建 sys view，刷新关键 ANALYZE 与 MV 调度全局变量，最后发布 store bootstrap version。
4. bootstrap 锁释放后，工厂安装 serving DDL runtime，启动 Domain，协调 Starter bootstrap，初始化 stats、TTL manager、MV maintenance service，并返回可服务的工厂。
5. `pkg/server/runtime.rs::ConcreteSessionDriver` 共享工厂的 `Arc<Domain>`；每条连接的 worker 在该 Domain 上创建 `ConcreteSession`。`ConcreteSession::new` 为连接建立独立 `SessionState`，并从系统表及 Domain 缓存加载持久化全局变量。
6. SQL 执行由同模块其他文件对 `ConcreteSession` 的 impl 扩展完成，结果以 `ConcreteRecordSet` 返回；协议层读取列元数据与行，结束时显式 `close`。

测试路径 `CreateAnalyzeSession` 使用 wall-clock TSO 的内存 KV，关闭 schema/stats lease，初始化 Domain 后调用同一个 `BootstrapCanonicalDomain`，再尽力初始化统计模块，因此测试覆盖真实事务和系统表，而非伪造结果映射。

会话引导从 `mysql.global_variables` 读取刷新历史与日志清理历史保留时间，服务注册时从 Domain 取值。

## 数据与状态

`SessionState` 按生命周期可分为以下几组：

- 连接/语句可见状态：当前库、告警队列、last message/query、协议 capability、affected rows/last insert ID/found rows、慢日志和 statement summary。
- 事务状态：`transaction`、固定的 `transaction_info_schema`、隔离级别与模式、savepoint、锁集合、写键、冲突上下文、commit/start timestamp、临时表事务记录和待提交统计增量。
- 规划状态：prepared statement 映射、实例/会话计划缓存标记、catalog version、optimizer fix control、MPP/TiFlash/paging/动态裁剪等开关。
- 元数据状态：会话局部临时表优先遮蔽 Domain；`mdl_tables`/`mdl_databases` 在首次真实表访问时固定事务可见元数据；stale/snapshot read 会跳过 MDL。
- 资源状态：RU pending/delayed、`SQLKiller`、session/statement 内存 tracker、CTE scope、store-read 延迟错误、pessimistic lock TTL。

共享边界是 `Arc<Domain>`、`Arc<SessionVars>`、`Arc<TransactionMDL>`、`Arc<SQLKiller>` 和线程安全的实例计划缓存；会话局部可变部分主要通过 `RefCell`/`Cell` 存放。`ConcreteSession::clone` 共享同一 `Rc<ConcreteSessionInner>`，不是复制一份状态；`CanonicalSessionFactory::create_session` 才产生拥有独立 `SessionState` 的新会话。

## 依赖与调用关系

RustCodeGraph 对 `BootstrapCanonicalDomain` 给出的直接上游是 `CanonicalSessionFactory::from_tikv_store_with_server_info_options`、`from_storage_for_test` 和 `CreateAnalyzeSession`；其下游包括 `build_bootstrap_view_table`、`runtime_privilege_handle`、`finish_store_bootstrap_version`、`ConcreteRecordSet::next_row` 及 Domain storage/global-variable API。`CreateAnalyzeSession` 的调用者覆盖 session、executor 和独立集成测试；`SplitSQLStatements` 直接被服务器普通/流式查询路径调用。

主要 crate 依赖由 `pkg/session/Cargo.toml` 证明：

- 存储与元数据：`astersql-kv`、`astersql-store`、`astersql-meta*`、`astersql-infoschema*`。
- 生命周期与后台组件：`astersql-domain*`、`astersql-owner`、`astersql-ddl*`、`etcd-client`、`tokio`、TTL/MLog/extworkload 相关 crate。
- SQL 与协议数据：`astersql-parser*`、`astersql-planner-*`、`astersql-executor*`、`astersql-sessionctx-*`、`rust_decimal`、`chrono`/`chrono-tz`。
- 资源与观测：`astersql-util-memory`、`astersql-util-sqlkiller`、statistics、resource group 与 logging crate。

生产调用证据还包括：`cmd/tidb-server/main.rs` 构造工厂；`pkg/server/runtime.rs::ConcreteSessionDriver::new` 克隆其 Domain；`pkg/session/runtime/crossks_runtime.rs` 使用 `from_crossks_tikv_store`；`pkg/testkit/mockstore.rs` 复用工厂和 `create_session`。

## 错误处理与边界

工厂的诊断启动调用直接用 `?` 传播失败，本分支没有显式 `domain.close()`；不能将下面常规启动分支的关闭保证套用到此处。诊断启动拒绝未 bootstrap、缺失 SQL version 或 KV/SQL version 不一致的 store；不会借此触发升级。缺失的 reader 表按空数据处理，扫描和解码错误会传播；权限跳过配置不跳过绑定读取。绑定时间当前使用 `BindingTime::now()`，并非恢复持久化时间。缓存 merge/upsert 逐步生效，后续失败没有本函数级缓存回滚；只读指不写这些持久化表，不表示不改变内存缓存。

本文件统一返回 `SessionResult<T>`。外部错误通常经 `session_error(context, error)` 或 `SessionError::with_source` 增加动作上下文并保留 source 链；这使 `SessionWarning::from_error` 和 AutoID 回归测试可以识别底层错误类型。

`CanonicalSessionFactory` 的关键失败路径会在返回前调用 `domain.close()`，包括 server-info 注册、跨 keyspace 工厂安装、bootstrap、serving DDL、Domain start、TTL/MV 启动及 Starter 协调失败。stats 初始化与非 GCV2-worker 的 external workload manager 初始化被设计为记录日志并继续；GCV2 worker 配置错误则是致命错误。bootstrap SQL 大多用 `?` 立即传播，变量迁移事务在错误时尽力 `ROLLBACK`。

明确的输入边界包括：非法时区返回 `None`；非有限浮点 prepared 参数、非法 decimal、auto-ID 溢出、缺少/重复 bootstrap 元数据、非单条或非 DML Starter SQL均返回错误；`ConcreteRecordSet` 关闭后读取报错，store-read 错误会先关闭结果集。`mdl_stats_table` 遇到事务中 public column 身份变化时记录 metadata error，调用方 `register_statement_mdl` 再把它提升为语句错误。

## 并发与资源生命周期

服务工厂在正常 bootstrap 时注册 MV 维护服务，待系统表就绪后启动。TiKV 服务服从 namespaced etcd；本地存储仅启动本地调度。诊断模式和轻量测试 bootstrap 跳过自动启动。

`ConcreteSession` 使用 `Rc`、`RefCell` 和 `Cell`，说明一个具体会话设计为归属于单个连接 worker，而不是跨线程共享；生产服务器正是在每连接线程内驱动它。跨会话/跨线程资源通过 `Arc` 或锁保护：Domain、实例计划缓存、MDL、killer、etcd client 及后台运行时可共享，连接 ID 和 trace count 使用原子类型。

`CanonicalSessionFactory` 的生命周期先 init/bootstrap、后 start/background workers；任一步关键初始化失败都关闭 Domain。`BootstrapOwnerLock` 的 `Drop` 会用自有 Tokio runtime 释放分布式锁，释放失败仅记录告警。`ConcreteRecordSet::close` 取消未消费的延迟 store read 并清空缓冲。`RuntimeStore` 用 `Mutex<Option<S>>` 将 store 所有权一次性移交给 Domain，用 `RwLock<Option<Arc<Domain>>>` 让后续测试会话取得同一 Domain。

MDL 生命周期以事务为界：首次真实表访问调用 `TransactionMDL::begin_table`，核对最新 schema 后 `finish_table`；表消失、非 public 或身份冲突时移除锁。局部临时表、全局临时表、stale/snapshot read 和 restricted SQL有不同跳过规则，扩展这里时不能把所有表统一处理。

`ConcreteRecordSet::from_deferred_rows` 让一次性读取闭包在首次 `next_row` 时生成行。关闭时释放未运行的闭包，读取错误会关闭结果集。进入可跨线程的测试接口前，先在会话线程上读取惰性结果。

## 与 Go 版本的对应关系

会话状态分别保存受限 SQL 与物化视图维护标记。这两个标记随会话初始化，并在检查锁定读目标时同时生效。

新增内部 collector 与 MV 扫描计数状态，随 canonical session 创建；嵌套维护 guard 保留已有 collector 身份，计数由固定快照的真实 KV 迭代器更新。

主要 Go 对照是 `pkg/session/session.go`：Go `session` 同样持有 txn、Domain/store、`SessionVars`、schema validator、计划缓存、统计 collector、session manager 和异步提交资源；Rust 将大量散布在 Go session/context 中的兼容状态集中进 `SessionState` 与 `ConcreteSessionInner`。Go `bootstrapSessionImpl` 的“检查版本—bootstrap/upgrade—初始化全局变量—创建会话—启动 Domain/后台循环”被 Rust 的 `CanonicalSessionFactory::from_tikv_store_with_server_info_options` 与 `BootstrapCanonicalDomain` 共同承接，但不是逐字段一一复刻：Rust runtime 仍是独立的 concrete ABI，`pkg/session/runtime.rs` 明确说明完整 `sessionapi::Session` 是另一边界。

Rust 的 `pkg/session/runtime/session_test.rs::fixed_time_zone_range_matches_go_parse_time_zone` 额外验证边界及畸形符号。

Rust 当前实现聚焦 canonical Domain、系统元数据与已移植后台组件；没有证据表明 Go session 的所有 collector、extension、cursor 或异步 commit 等字段均由本文件完整实现，因此不能把两者描述为完全等价。

## 扩展指南

- 新增会话变量或执行期开关时，优先修改 `SessionState` 默认值、`ConcreteSession::apply_persisted_global_variable`（若为持久化全局变量）以及真正消费该值的同目录执行模块；同步增加独立 `*_test.rs`，不要把测试放入本文件。
- 新增生产启动组件时，接入 `CanonicalSessionFactory::from_tikv_store_with_server_info_options`，为每个失败分支明确决定“关闭 Domain 并失败”还是“记录告警降级”，并验证资源的逆序清理。
- 新增 bootstrap/upgrade 元数据时，接入 `BootstrapCanonicalDomain`、`ensure_canonical_ddl_system_tables`、`upgrade_canonical_domain` 或 `CanonicalBootstrapSchemaRuntime` 中语义最窄的位置，并与 `pkg/session/session.go`、`pkg/session/bootstrap*.go` 及 `pkg/meta/metadef` 的权威 DDL 对齐。
- 修改事务表解析或 MDL 时，从 `local_temporary_table`、`resolve_runtime_table`、`mdl_stats_table`、`register_statement_mdl` 和 `transaction_mdl_schema` 这一组整体评估；风险集中在 stale read、临时表遮蔽、RC 与 RR 的 schema 可见性差异。
- 修改协议结果或 prepared 参数时，同步检查 `pkg/server/runtime.rs` 的 metadata/execute 路径、`ConcreteRecordSet` 关闭语义及 `pkg/session/runtime_test/session.rs::production_record_set_and_connection_state_do_not_depend_on_test_traits`。
- 修改共享/局部状态边界时，保持 `ConcreteSession` 单线程归属和 `CanonicalSessionFactory` 跨会话共享边界；不要仅为可跨线程而把 `Rc<RefCell<_>>` 机械替换为锁，这会改变借用失败、性能与生命周期语义。

兼容风险主要是 Go session 行为漂移、系统表版本不一致和协议状态差异；正确性风险主要是 bootstrap 部分成功、MDL 固定错误或会话状态串扰；性能风险主要是扩大锁范围、重复扫描系统表、在热路径克隆大状态或错误地串行化共享 Domain 操作。

## 连接方言身份

`ConcreteSessionInner.sql_dialect` 在构造时固定，独立于可变 SessionState、SQLMode 和 capability。`new` 保持 MySQL 默认，`new_with_dialect` 在首次 SQL 前接受显式身份；事务结束、错误恢复和会话克隆不改变身份。


## 2026-10-24 预处理语句身份承接

具名 SQL 预处理记录和协议预处理缓存状态保存创建连接的 SqlDialect；缓存失效只重置 planned，Close/reset 随所属会话清理记录。

## PostgreSQL 转换的拆句门禁（2026-10-24）

真实 listener 在派发 SQL 前的拆句校验使用 SplitSQLStatementsWithDialect；ConcreteTiDBContext 保存建立连接时的不可变身份，普通和流式请求均传入同一身份。原 SplitSQLStatements API 保持 MySQL 默认。此处仍先校验完整 SQL 再按原引号/注释边界拆分，不重写转换或参数。


## float4数组与原始binary32位型（任务31）

ConcretePreparedArgument新增Float4Bits(u32)/Float4Array(Vec<u8>)，普通sql_literal明确拒绝这两种私有参数；SessionState保存仅本次prepared绑定的pg_bound_float4_constants，沿既有连接隔离与执行后恢复生命周期。

验证与兼容性范围见 `docs/postgresql-pg05-array-float4-evidence.md`；测试位于对应独立测试文件，生产文件不嵌入单元测试。


## float8数组与binary64位型（任务32）

ConcretePreparedArgument补Float8Bits(u64)/Float8Array(Vec<u8>)；私有载体必须经typed binder，不生成可伪造的公开SQL文本。

行为证据与本机验证限制见 `docs/postgresql-pg05-array-float8-evidence.md`；测试保持在同目录独立测试文件。


## SRF暂停恢复与释放（任务29）

`ConcreteRecordSet`可选择持有线程绑定的PgSrfRows，next_row按需消费并在LIMIT、错误、耗尽或close释放。`has_live_srf`区分活状态与物化结果，truncate_rows同时约束活结果。TestRecordSet保留Send约束，`into_test_record_set`在原会话线程物化活结果后返回BufferedRecordSet；没有unsafe Send或新worker。


### 来源 964af3fa46 的局部接线

SessionState.import_query_schema 仅由独立 IMPORT worker 安装；runtime_stats_table 优先从该最小 schema 获取已校验的来源定义，同时数据读取固定捕获的 MVCC ReadTS。普通会话字段默认 None，继续使用既有 snapshot/Domain schema。对应 query_source.go 的 BuildMinimalInfoSchema 消费所需接线。

### 来源 f95ec32c8c 的局部增量

new_with_global_accessor 保留普通会话局部初始化顺序，完成构造后才安装目标 runtime 的 GlobalVarsAccessor，顺序与 Go createCrossKSSession 一致。该入口保留 MySQL 方言，跳过实例内存仲裁器的重复初始化，避免目标租户配置污染当前实例。构造期继续使用原访问器，避免变量校验递归进入正在冷加载的目标缓存。普通 new_with_dialect 与 PostgreSQL 入口传 None，保留既有路径。对应 Go createCrossKSSession 的访问器赋值；缓存查询用池会话，但构造不递归读取缓存。

## 写入 CTE 同语句源视图（任务22）

`ConcreteSessionInner.pg_move_read_view` 保存有界写入 CTE 的源表 ID 与 Rc 不可变行集，仅在该语句执行期间存在，不替代事务或存储快照。

## 2026-11-07 目录任务26：真实函数签名可见性

会话状态增加临时扩展声明集合，归已有临时namespace及连接生命周期所有；持久声明仍只存共享标准记录。

`pg_namespace_dirty` 表示当前用户 KV 事务暂存了 namespace 变更，初始为 false；提交/回滚尝试时取走，用于提交阶段串行与冲突检测。namespace 数据本身保存在原事务，未另建会话内影子目录。

## MySQL 时区生成列索引

慢速索引检查开关和事务断言级别保存于具体会话。默认保持快速检查与常规断言级别。

## 13377f0999b 慢查询行状态

`slow_query_plans` 的每行在 query、plan、read-pool 详情之外保存可选 `slowQueryKey`。`None` 表示没有可回查的缓存身份；`Some` 由 adapter 或直接 SELECT 回退路径产生，供本地与集群系统表在读取时查询进程缓存。该状态仍归单个 ConcreteSession 生命周期所有，不保存原始 SQL 本身。
