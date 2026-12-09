# `pkg/session/runtime/dispatch.rs`

## 文件定位

`SessionPlanReplaySource` 把当前 `ConcreteSession` 适配为 Domain Plan Replayer 的数据源，并由 `execute_plan_replayer_dump/load` 负责归档写入和回放。

## 核心职责

`SHOW BUILTINS` 从正式表达式注册表返回按名称排序的结果，列名为 `Supported_builtin_functions`。

1. `execute_with_logger_and_hook` 将 SQL 解析为一个或多个 AST，逐条初始化 statement context、trace、RU、hint/binding、内存 tracker、告警与慢日志上下文，再调用 `execute_statement`。
2. `execute_statement` 执行统一前置校验并按 AST 动态类型分发。它处理会话/权限/事务控制、DDL、DML、查询、EXPLAIN、PREPARE/EXECUTE、Plan Replayer、绑定、管理语句等；具体业务操作尽量下沉到相邻 runtime 子模块。
3. `execute_prepare`、`execute_prepared` 与 `execute_simple_prepared_select_through_adapter` 管理命名预处理语句、参数绑定、schema/事务上下文感知的计划缓存，以及简单主键查询的 typed adapter 快路径。
4. `SessionPlanReplaySource` 把当前 `ConcreteSession` 适配为 Domain Plan Replayer 的数据源，并由 `execute_plan_replayer_dump/load` 负责归档写入和回放。
5. `record_replica_read_request`、`record_select_request`、`record_statement_metric`、`record_runtime_statement_plan`、`record_last_query_info` 和 `log_general_query` 发布执行观察数据。
6. `split_statement_sql`、`quote_argument`、`bind_parameters` 提供多语句文本切分和测试/内部 prepared 参数替换；前两者由 `runtime.rs` 在 crate 内重导出。
7. `Drop for ConcreteSessionInner` 在会话销毁时释放 prepared 配额、回滚残留事务、清除 MDL/行锁及事务观测表。

## 主要符号

- `SessionPlanReplayerTaskSource` 在独立的内部会话中绑定捕获任务 SQL 参数，通过现有 `EscapeSQL` 执行模板并收集结果。
- `SessionPlanReplaySource<'a>(&'a ConcreteSession)`：私有适配器，实现 `astersql_domain::plan_replayer_dump::PlanReplaySource`。它从会话解析表/视图依赖，执行 `SHOW CREATE`/`EXPLAIN`，导出 binding；`stats`、TiFlash 副本、配置等部分目前返回精简占位内容，不能理解为 Go Plan Replayer 的完整等价实现。
- `strip_optimizer_hint_comments`、`binding_sql_parts`：为 binding SQL 提取原始语句和带 hint 语句；前者只剥离闭合的 `/*+ ... */` 并规范化空白，未闭合 hint 会原样保留剩余文本。
- `null_safe_duration_parameter_column`：仅识别 `TIME 列 <=> 参数` 及其交换形式，供命名预处理缓存准入在表达式工厂执行前排除需要按当前值精化的比较。
- `dp_join_reorder_ignores_leading_hint`：当高级 join reorder 启用、表源数在阈值内且存在 `LEADING` hint 时识别不适用组合，外层据此产生 warning。
- `validate_alter_column_charset`、`format_placement_policy_options`、`sql_option_u64`：分别处理 ALTER 列字符集/排序规则一致性、placement 选项序列化及 SQL 选项中的无符号整数提取。
- `ConcreteSession::execute_statement(&dyn ast::Node, Option<&str>)`：核心 AST 分发器，返回 `Option<ConcreteRecordSet>`；`None` 表示无结果集的语句。
- `ConcreteSession::execute_with_logger_and_hook`：完整语句生命周期协调器。`execute_with_logger`、公开 `execute`、强制慢日志入口和请求局部 failpoint hook 最终汇入此处。
- `ConcreteSession::execute_mysql_text_fallback`：供 MySQL 会话线程重做 COM_QUERY 的最后一条语句。该入口独立持有本次解析警告，成功后在执行警告之后写入前序语句和当前语句的解析警告，并同步 `SHOW WARNINGS` 使用的诊断状态。原始 TiFlash 超时随后由连接层附加。
- `ConcreteSession::execute_prepare` / `execute_prepared`：SQL `PREPARE`/`EXECUTE` 路径；区别于文件末尾 `TestSession::PrepareStmt`/`ExecutePreparedStmt` 的数值 ID 测试接口。
- `ConcreteSession::record_select_request`：构造一个主请求和若干辅助请求，用 scoped threads、`Barrier` 与原子计数记录并行分支和 store 选择；结果写入 `SessionState::last_select_request` 供确定性检查。
- `split_statement_sql`：识别单/双引号、反引号、反斜杠、块注释、`#` 注释及符合 MySQL 空白规则的 `--` 注释，只在这些结构之外按分号切分。
- `quote_argument` / `bind_parameters`：字符串转义和 `?` 替换。后者不替换引号内问号，支持测试协议的 NULL/数值标记，并拒绝参数过少或过多。
- `Drop for ConcreteSessionInner`：会话资源最终清理防线。

## 执行流程

`KILL TIDB QUERY <id>` 在 Global Kill 开启时解码数值连接 ID。连接 ID 必须完整且属于当前会话管理器的实例，目标必须出现在管理器的进程快照中并与发起会话的登录用户名一致。满足条件后通过管理器只中断目标查询，语句成功且不产生告警。原有自连接分支仍按原路径处理。

63ec01b244：语句执行入口调用 MV 模块的 shadow 访问校验。仅 MySQL 的非 restricted SQL 受此检查；维护会话继续通过既有路径加载影子表，用户不能直接写入/ALTER/DROP shadow，也不能以 JOIN 读取 shadow 绕过私有对象边界。PostgreSQL 的既有派发不进入该检查。

05fd982b2d：PURGE 的内部调用标志从当前会话 in_restricted_sql 读取（先复制再调用，避免跨执行持有 RefCell 借用），自动 NEXT 调度/日志通过真实 SQL 生效。RefreshMaterializedViewStmt 在已有 purge/cancel 邻近分支调用 execute_refresh_sql，返回普通刷新无结果集或 DRY RUN/PROFILE 单列结果集。预处理语句执行重入该分支，复用同一事务拒绝规则；PostgreSQL 方言由刷新入口拒绝，不改共享协议/类型逻辑。

71c0fd6f3fe：统一前置校验在活动或待用的陈旧只读事务中检查 `CompareMaterializedViewStmt.OutputTable`。无输出的比较仍可读取历史快照；带 `OUTPUT INTO TABLE` 的形式在权限、快照解析和内部输出会话创建前返回与 Go 一致的只读事务错误，因此不会创建输出表，也不会提交、回滚或替换原事务快照。

`ShutdownStmt` 在既有 SEM 检查之后走最小直接分发：除 skip-grant-table 和无登录身份的内部会话外，用现有权限缓存及 active roles 检查 `ShutdownPriv`；失败返回1227，成功调用 `astersql_executor::simple::scheduleProcessShutdown(1s)` 并立即返回无结果集。消费者发送真实 SIGTERM，最终走 cmd 的 canonical server 清理；不接管其他 generic SimpleBackend 能力，不改变 PostgreSQL 解析、事务或协议分支。

诊断模式在每条已解析 AST 进入语句循环后首先检查：仅非 restricted SQL 调用 `diagnostic_sql::is_diagnostic_sql_allowed`，传入当前库和 InfoSchema 的 view 判定；拒绝时立即返回只读模式错误。该检查早于 scalar-subquery registry 清理、过期事务处理、告警重置、tracker 与语句 guard 建立，因此拒绝分支没有进入后续正常语句收尾链。

1. `ConcreteSession::execute(sql)` 调用 `execute_with_logger(sql, None)`，再进入 `execute_with_logger_and_hook`。入口先恢复未完成的 ADD INDEX 任务，并处理请求局部 `mockGetTSFail` 注入。
2. SQL 按当前 `sql_mode` 解析；restricted SQL 会暂时去除 `NO_BACKSLASH_ESCAPES`。AST 列表与 `split_statement_sql` 产生的原文本片段按索引配对，因此每条语句保留自己的日志/hint 文本。
3. 每条语句先清除 scalar-subquery registry，设置 EXPLAIN 上下文，重置 DistSQL-cache、warning 和统计同步等待状态；随后生成 trace ID，建立 statement RU scope 和挂到 session tracker 的内存 tracker。
4. `StartStatementHintsWithBindings` 同步全局 binding，选择普通语句、prepared 模板或 EXPLAIN 子句作为 hint 匹配对象，并用 guard 保证 `SET_VAR` 等临时变量在末尾恢复。
5. `begin_statement_memory_arbitration` 成功后调用 `execute_statement`。该分发器先设置本语句是否写入、`SQL_NO_CACHE` 状态，执行 SEM/NextGen/stale-read 前置限制，然后按 AST 类型路由。
6. 分发的主要顺序是：数据库/Plan Replayer/用户权限与 binding；隐式提交型 DDL；导入与管理语句；事务和会话控制；DML；EXPLAIN/集合操作/DO/SELECT；最后是 PREPARE、EXECUTE、DEALLOCATE。未识别 AST 返回“需要完整 planner/executor session ABI”。顺序很重要，例如权限/DDL 必须在普通查询分支之前处理。
7. SELECT 会依次尝试 information schema、deadlock/DDL/statistics 系统表、完整关系查询、精简关系查询、常量查询，最后才落到会话 KV 兼容读取。表查询前会确保隐式事务、校验 read TS、登记 MDL并检查 GROUPING/`ONLY_FULL_GROUP_BY`。
8. 执行后统一记录指标/计划/General Log，合并 statement warnings，完成事务观察并恢复 hint 状态；随后写慢日志和 last-query-info，结算内存 tracker。
9. 成功结果还会应用 SHOW `WHERE` 过滤、`sql_select_limit` 截断，并更新 `FOUND_ROWS`/`ROW_COUNT`/`LAST_INSERT_ID`。任一执行、hint 恢复或事务观察错误都会终止当前批次并向调用者传播。

Prepared 路径中，`execute_prepare` 只解析并验证单语句，然后保存 SQL、当前数据库和缓存元数据。`execute_prepared` 读取用户变量、校验 LIMIT 参数、绑定 marker，并依据全局 cache generation、catalog version、事务/脏表上下文、参数形状、partition pruning、NULL/负无符号比较、hint/binding 等因素决定复用或重建计划。满足严格条件的单表列投影/主键等值 SELECT 可进入 typed adapter；不满足或 encoder 不支持时安全回退普通执行。

在诊断白名单和 SEM 检查之后，`RecommendIndexStmt` 的 RETURN RESULT 动作交给 `recommend_index_result`，通过惰性结果集读取推荐行及规划错误。

## 数据与状态

主要可变数据位于 `ConcreteSession::state: RefCell<SessionState>`，本文件读写以下类别：当前数据库、事务与 stale-read 时间戳、prepared 映射及计划缓存标志、用户变量、binding 观察、warning、DML report、协议状态、最后查询/计划/副本读请求、临时表和事务写集合。`RefCell` 表明这些操作依赖会话线程所有权，不提供跨线程共享的内部可变性。

`execute_statement` 用局部 `StatementMDL` RAII guard 保存并恢复 `mdl_autocommit_write`；若语句进入时不是写路径且结束后没有事务，它清理 transaction MDL、表/库集合及 metadata error。事务开始、隐式提交、提交/回滚和 stale read 的真实状态转换委托给 `transaction.rs` 中的方法。

Prepared 状态同时有两套接口：SQL `PREPARE name` 使用 `prepared_by_name: HashMap<... NamedPreparedStatement>`；`TestSession` 二进制风格接口使用数值 ID 的 `prepared` 映射。全局配额通过 `runtime_prepared_stmt_reserve/release` 维护，替换/DEALLOCATE/会话 Drop 都需要同步释放或删除 typed plan。

每条语句拥有独立的 `Tracker`、RU scope、trace context、hint guard 和 warning 集合。执行成功后 tracker 被 detach，仅最后一个 tracker 保留用于观察；慢日志可立即写入，也可在 `defer_protocol_finish` 时排入 `pending_protocol_slow_logs`。

Plan Replayer load 会暂时执行 `SET FOREIGN_KEY_CHECKS = 0`，按归档路径排序创建数据库/对象，再恢复为 1 并加载 binding。当前实现如果中途返回错误，没有单独的 guard 保证该变量恢复，这是扩展或修复时应关注的状态边界。

## 依赖与调用关系

上游已验证入口：

- `runtime.rs` 声明私有 `dispatch`，并从中重导出 `quote_argument`、`split_statement_sql`；`runtime/session.rs::SplitSQLStatements` 调用后者。
- `ConcreteSession::execute` 是 runtime 测试和同 crate 业务代码的主要文本 SQL 入口；`TestSession::Execute` 将结果包装成 trait object。
- `runtime_test/session.rs` 调用 `ExecuteWithSlowLogLogger`；`tests/realtikvtest/sessiontest/session_fail_test.rs` 调用 `execute_with_failpoint_hook`。
- `ttl_timer_store.rs`、`ttl_worker_session.rs`、`starter_bootstrap_file.rs` 和 `runtime/session.rs` 复用 `quote_argument`。

下游依赖按职责分组：

- 解析/AST：`astersql-parser`、`astersql-parser-ast`、`astersql-parser-mysql`；
- 计划与执行：`astersql-planner-core*`、`astersql-executor*`、`planning.rs`、`typed_adapter_bridge.rs`；
- 存储/事务：`astersql-kv`、Domain storage、`transaction.rs`、`relational_scan.rs`；
- DDL/DML/查询：同目录 `ddl.rs`、`dml.rs`、`query.rs`、`source.rs`、`statistics.rs`、`system_query.rs`、`control.rs` 等；
- 会话治理：`astersql-sessionctx-*`、binding、privilege、SEM、resource group、SQLKiller、memory tracker、metrics/log/trace；
- Plan Replayer：`astersql-domain::{plan_replayer, plan_replayer_dump}`、`astersql-util-replayer`、`astersql-planner-extstore`。

RustCodeGraph 的文件节点报告 `dispatch.rs` 被 11 个文件使用，并展示了 `pkg/session/runtime/ddl.rs` 等直接关系；对本文件 `impl ConcreteSession` 方法执行的精确 callers/callees 查询没有返回方法边，因此以上方法级关系进一步由模块重导出和仓库调用点核对，而非把缺失图边当成“没有调用”。

## 错误处理与边界

直接执行单表 GROUP BY 时，`validate_only_full_group_by` 读取语句可见的表元数据，并复用规划器的普通唯一键依赖检查。部分唯一键无法使未分组的投影列通过检查。

`TestSession::PrepareStmt` 在诊断模式且非 restricted SQL 时于解析前拒绝，即使 SQL 本身是可读语句也不能走二进制 prepare；restricted SQL 保留内部执行入口。允许列表判定属于 `diagnostic_sql.rs`，不能把所有 SELECT 都视为允许。`sync_global_bindings` 改为 `pub(super)`，供诊断元数据加载后刷新会话绑定。

本文件统一返回 `SessionResult<T>`，底层错误通常通过 `session_error(context, error)` 或 `SessionError::new` 增加语境。解析错误、权限拒绝、非法 stale-read 写入、缺失表、未知 prepared 名称、参数数量不匹配、计划缓存校验失败、存储错误和 hint 恢复错误均向上返回；多语句执行在首个错误处停止。

重要行为边界包括：

- SEM 下 restricted SQL 要求 `RESTRICTED_SQL_ADMIN`；NextGen 下特定系统库/表 DDL被拒绝。
- stale transaction 和 pending snapshot 都禁止写入与 locking SELECT；EXPLAIN/EXPLAIN ANALYZE 对 DML 也有对应限制。
- stale transaction 和 pending snapshot 对 `COMPARE MATERIALIZED VIEW` 保留无输出的只读形式，但拒绝带 `OUTPUT INTO TABLE` 的写入形式；拒绝不消费待用时间戳，也不改变活动事务的 start/read TSO。
- `BATCH` AST 通过 `nontransactional::check_pending_txn_read_ts` 校验待用的一次性读时间戳。拒绝时保留时间戳供后续查询使用，完整批作业执行仍需接入 `HandleNonTransactionalDML`。
- 非临时表 DDL、资源组 DDL及用户/权限变更遵循相应隐式提交边界；本地临时表创建被排除在普通 DDL 隐式提交之外。
- `EXPLAIN FORMAT=RU` 必须和 ANALYZE 一起使用；非 ANALYZE EXPLAIN 的受支持子句有显式类型限制。
- `split_statement_sql` 只负责把原 SQL 配给已解析 AST，不代替 parser；`bind_parameters` 是测试/内部适配层字面量替换，不应作为通用 SQL 参数协议。
- OOM action 为 Cancel 且未启用 rate-limit 时，执行后的估算内存费用可能转换成 `[executor:8175]`；否则 tracker 使用日志或限速 action。
- `PLAN REPLAYER CAPTURE/REMOVE` 在进入 executor 前校验摘要。注册前检查请求用户对捕获任务表的 SELECT 权限。通过校验后由内部会话执行注册或注销。
- `SessionPlanReplaySource::stats` 等返回当前 Rust runtime 的简化数据。

## 并发与资源生命周期

`ConcreteSession` 的主体状态使用 `RefCell`/`Cell`，设计为归属一个会话执行线程；不能据此假设同一实例可并行调用。跨请求取消通过共享 `Arc<SQLKiller>` 与原子 connection ID 传播。

`record_select_request` 是文件内显式并发点：它用 `std::thread::scope` 为每个请求分支启动 scoped worker；`Barrier` 让分支同时进入 dispatch，`AtomicUsize` 统计实时与最大并发，`Mutex<Vec<_>>` 收集结果，scope 退出保证 worker 已 join，随后按 branch 排序以恢复确定性。request 使用 `Arc`，记录地址用于确认分支持有独立请求对象。

每条 SQL 的资源顺序由局部对象约束：RU scope、hint guard、内存 arbitration guard、statement tracker 和 `StatementMDL` 均在语句结束时结算/恢复。即使 `execute_statement` 返回错误，外层仍记录 General Log、warning、慢日志、last query info，并尝试恢复 hint；但执行错误优先于后续恢复/观察错误返回。

会话析构时 `ConcreteSessionInner::drop` 清理 MDL，按两套 prepared 容器计数释放全局配额，回滚仍存活事务，释放该 row-lock owner 的所有锁，并从 `RUNTIME_TXN_INFOS` 删除记录。析构中的事务回滚错误被忽略，因为此时已经无法向调用者报告。

## 与 Go 版本的对应关系

MySQL SQL 执行在访问数据前校验当前 AST 的锁定读目标，并将根 SELECT 的显式 `OF` 表 ID 写入语句上下文。文本 `PREPARE` 先用同一校验检查原始 AST，再登记语句。

来源 `a4ac9ef7680564e0150c1f9b8c6b62a551bf6c7b` 的 ANALYZE 测试使用带实例 ID 的连接，从独立会话发出 SQL KILL 并检查告警。Rust 的局部接线复用全局连接 ID 解码器和会话管理器的进程快照及 `Kill`。当前接线覆盖同实例、同登录用户名的显式 `KILL TIDB QUERY`，未接入 Go 的跨实例转发与管理员跨用户路径。

这是 `b173173724615ea630d54a253dd160f05052c2a4` 的必要局部生产接线：使 SQL SHUTDOWN 消费同一 drain 配置，而不是只构造未执行 Operation。原有 statement/SEM/权限设施复用，未补建整个 SimpleBackend。

- Rust `execute`/`execute_with_logger_and_hook` 对应 Go `(*session).Execute` 的文本解析入口，以及 `ExecuteStmt`/`executeStmtImpl` 的逐语句生命周期；Rust 当前支持多语句列表，而 Go 注释标明的旧 `Execute` API只接受单语句。
- Rust `execute_statement` 将一部分 Go `executeStmtImpl` 中的前置/收尾职责与具体 AST 分发集中在同一文件；Go 主路径通过 compile 后的 `executor.ExecStmt` 统一执行，因此两者是契约对齐而非结构一一对应。
- Rust `execute_prepare` 明确采用“PREPARE 只解析，EXECUTE 再计划”的 SQL 路径；Go `PrepareStmt` 当前会创建 `PrepareExec`、预处理并支持 prepare dedup cache。Rust `execute_prepared` 自行维护 named plan-cache 与 typed adapter 快路径，不能视为 Go `PlanCacheStmt` 内部实现的逐行翻译。
- Rust `TestSession::PrepareStmt`/`ExecutePreparedStmt` 对应 Go 数值 ID API 的用途，但 Rust 测试接口通过文本替换后重新执行，和 Go `ExecutePreparedStmt` 构造 `ast.ExecuteStmt`、携带表达式参数的生产协议不同。
- Rust `log_general_query` 对齐 Go `logGeneralQuery` 的核心字段：连接、用户、schema version、事务时间戳、隔离/悲观模式、当前库和 SQL；Go 还具有参数脱敏/替换等更完整的生产日志语义。
- Rust 的注释和逻辑刻意复现 Go 的 DDL 隐式提交、statement context reset、Plan Replayer schema 顺序、prepared cache 命中跳过优化等行为；差异或尚未接线项在代码中以显式错误/占位值暴露。

## 扩展指南

新增 AST 语句时，应先判断它属于前置安全校验、隐式事务边界还是普通执行分支，再在 `execute_statement` 的正确顺序中接入，并把具体实现放到对应独立模块。不要把大型 DDL/DML 算法继续堆入本文件；本文件应保留跨语句协调与路由职责。

修改查询路径时需同步检查：`record_replica_read_request`、MDL、stale read/read TS、`ONLY_FULL_GROUP_BY`/GROUPING 校验、SELECT INTO、结果限制及事务观察。新增写语句还需加入 `writes`、stale-read 禁止列表、内存费用和隐式事务/提交判断，避免只有执行分支而遗漏会话契约。

扩展 prepared cache 时必须同时考虑全局 generation、catalog version、当前数据库、事务/脏表上下文、参数 shape、partition 模式、binding hint 与 typed plan ID 的失效；释放路径至少覆盖替换、DEALLOCATE 和 Drop。参数语义变化应修改独立测试，不要在 `dispatch.rs` 内嵌测试。

来源 `239252b4e9771f9661c82dc3912bd8f82d2c72b2` 的必要局部接线：Go 在比较表达式构建期间对 `TIME <=> 非 TIME 参数` 按本次值精化并跳过计划缓存；Rust 会话层先于表达式工厂决定缓存复用，因此 `execute_prepared` 依据原始 AST 和表元数据，在准入阶段排除同一形状。该判断不影响普通 `TIME = ?`、非 TIME 列或非参数比较，实际值转换与无效值恒假仍由 expression 比较工厂负责。

修改 SQL 文本拆分或引用规则时，在 `pkg/session/runtime/dispatch_test.rs` 扩展独立单元测试，至少覆盖引号、转义、块/行注释和 MySQL `--` 空白规则。日志、慢日志和 statement 生命周期场景主要在 `pkg/session/runtime_test/session.rs`；failpoint 的真实 TiKV 入口在 `tests/realtikvtest/sessiontest/session_fail_test.rs`。本文件的其他行为还由大量 session compatibility/runtime 测试间接覆盖。

Plan Replayer 扩展应优先补齐 `SessionPlanReplaySource` 的真实 stats/TiFlash/config/metadata 数据，并为 load 期间 `FOREIGN_KEY_CHECKS` 使用可恢复 guard；同时核对 Go 对应归档布局与错误契约。涉及并行 SELECT 观察时，应保留 scoped join、确定性排序与 request 所有权不变量。

## 连接方言身份

`execute_with_logger_and_hook` 的普通 SQL 解析向 `parse_with_dialect` 传入会话固定身份；SQL mode 读取、归一化、错误映射和执行链保留。命名及协议预处理路径不属于本次普通查询接线。


## 2026-10-24 预处理语句身份承接

SQL PREPARE 保存并使用连接方言，EXECUTE fallback 使用该记录的方言重解析，具名计划复用比较身份；协议缓存失效保留身份。

EXECUTE 的 hint/binding 分析复用该记录的原始 AST，避免重新用默认解析器解析模板。


## float4数组与原始binary32位型（任务31）

正常parse与既有date常量恢复后调用apply_pg_float4_constants，再做真实ARRAY语义分析与共享执行；不绕开分析器或结果消费者。

验证与兼容性范围见 `docs/postgresql-pg05-array-float4-evidence.md`；测试位于对应独立测试文件，生产文件不嵌入单元测试。


### f137844d4f 读时间戳迁移增量

来源 f137844d4ff6fb8dc5cfa6963c23778ab15681db 的必要局部接线：复用既有 ShowStmtType::SessionStates 和 SetSessionStatesStmt AST，将本来源要求的系统变量迁移片段路由到 migration 模块；其他语句、PostgreSQL 协议/portal/SQLSTATE 和事务执行分派保持原路径。


### 来源 e48ac5fef19ea30a3cae73606ca8ad27c538e7f3 对齐

来源 e48ac5fef1 的必要局部接线：在 Arc 冻结之前把覆盖索引 DAG、键范围和并发放入本次 SELECT 请求，序列化或构造错误向上传播，资源组和副本作用域字段继续由现有流程设置。


## 来源 592082dee7299afe8f838cd3d45c7fe0a88c6aca 的局部对齐

`ConcreteSession::user_connection_quota` 在现有会话 worker 中读取 login_user 与 authenticated_host，以 NewUserPrivileges(runtime_privilege_handle(domain)).GetUserResources 查询既有账户资源，并返回 authenticated_user_string 与 u32 用户限额。缺身份或权限查询失败返回 SessionError；不建新权限子系统、不改变鉴权、SQL分发、PostgreSQL类型或事务逻辑。它仅为来源 server.go/user_connections.go 的建连配额提供必要的局部接线。


## 2026-11-01 INT4 FROM 序列行源

simple_typed_select_shape 排除 FunctionSource，防止将普通 FROM SRF 当作持久表交给扫描构建器；函数输出复用既有完整关系查询分派。


## SRF暂停恢复与释放（任务29）

SELECT结果的sql_select_limit经truncate_rows约束缓冲/活SRF两个形态；TestSession转换用into_test_record_set保留原Send缓冲契约，生产会话读取仍可按需推进。

## 来源 66d0e9e835392746f646a8d591b8908c7eec7fb1 的局部对齐

六种物化 SHOW 分发到 execute_show_materialized，消费已有 parser AST，不改 PostgreSQL 分支、协议或事务命令。该入口对应 Go ShowExec.fetchAll 增量。


### 59bfe3daab 局部增量

59bfe3daab 必要局部接线：在已有 MySQL runtime 分派中将 CompareMaterializedViewStmt 交给 execute_compare_sql；SEM 在分派前执行，PostgreSQL 方言路径保持隔离。


## 写入公共表搬移接线

PG 写入CTE只在 INSERT 分支、既有写入检查和 MDL登记后交给 execute_pg_move_insert；其他主语句保留 0A000 门禁。该分派不拆分SQL或另建执行器。


## 表授权（目录任务19）

PG视图创建登记默认表ACL；INSERT/UPDATE/DELETE在数据操作之前读取本表真实ACL，RETURNING、WHERE及UPDATE引用表达式另检查SELECT。旧原生记录保持原native路径；完整列授权和所有SQL语法不在本批次扩建。

## 2026-11-06 列授权事实与查询（任务20）

新PG视图初始化持久列ACL来源。INSERT显式目标和UPDATE赋值目标经pg_require_column_write_access校验精确列权限；DELETE等无列权限语义继续表授权。RETURNING、WHERE、UPDATE引用表达式的SELECT逐引用列经同一共享guard检查；常量赋值不凭空要求读取权限。

## 2026-11-07 目录任务26：真实函数签名可见性

SQL worker会话销毁清理其临时声明的真实工厂；原认证与有效角色设置路径不改。


## PG 活跃事务与锁探针

ConcreteSessionInner 析构在既有 KV 回滚后尽力撤销 PG XID，覆盖客户端断连；登记删除失败保守保留至节点租约过期。

## PostgreSQL 持久标量函数

含本库持久 SQL 函数的 SELECT 沿用 session 的关系表达式绑定和执行入口。PostgreSQL 集合查询通过既有关系执行入口处理各分支的签名、结果描述和 EXECUTE 校验。

## 来源 13377f0999b 的直接 SELECT 接线

`record_runtime_statement_plan` 记录语句前的慢查询行数，并只为前端 AST 为 `SelectStmtKind::Select` 的直接 SELECT 完成缓存决策。若 adapter 已产生慢查询行，复用其 key；否则在阈值为零的现有回退路径生成脱敏 query、digest、事务 TS 和查询时长并追加行。只有 session 的 `redact_log` 为 ON/MARKER 才非阻塞写入原始 SQL；EXECUTE、TABLE、VALUES、集合操作与脱敏关闭路径不写缓存，也不会重复添加 adapter 已记录的行。
