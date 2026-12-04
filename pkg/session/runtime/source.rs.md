# `pkg/session/runtime/source.rs`

## 文件定位

管理 CTE 生命周期：维护语句级嵌套作用域，按 delta 迭代递归 CTE，执行 UNION 去重、递归深度检查、panic 恢复和内存超额后的临时文件溢写。

## 核心职责

关系 SELECT 向正式 `SOUNDEX` 投影传递源字段类型，并对字节载体使用原始字节排序。Latin-1 表列经 `SOUNDEX` 投影时，`ORDER BY` 可按底层列的实际字节顺序返回结果。

1. 递归识别并执行表源：物理/临时表、事务 overlay、视图、虚拟系统表、派生表和 CTE 均被规范化为 `InsertSelectRows`。
2. 执行关系组合：支持 CROSS/INNER、LEFT、RIGHT、NATURAL/USING/ON、LATERAL，以及 UNION/INTERSECT/EXCEPT 的 DISTINCT/ALL 变体。
3. 编排完整 SELECT 阶段：WITH、FROM、WHERE、GROUP BY、HAVING、Projection、DISTINCT、ORDER BY、LIMIT，并为相关子查询合并外层行。
4. 管理 CTE 生命周期：维护语句级嵌套作用域，按 delta 迭代递归 CTE，执行 UNION 去重、递归深度检查、panic 恢复和内存超额后的临时文件溢写。
5. 提供查询结构辅助能力：收集物理表源、识别派生表和 stale-read 组合、识别可直接计数的 `COUNT(*)`/`COUNT(非 NULL 常量)`。

## 主要符号

- `trigger_recoverable_cte_failpoint`（第 20 行）：调用测试 failpoint，并用 `catch_unwind` 把字符串 panic 转为 `SessionError`；非字符串 payload 使用固定兜底消息。
- `RecursiveCteSpill`（第 41 行）：持有临时文件路径和已打开文件。`new` 最多尝试 16 个由进程 ID 与原子递增 ID 组成的独占文件名；`append` 写入自描述二进制行；`read_all` 解码；`Drop` 删除文件。
- `recursive_cte_values_size`（第 154 行）：以每个可空值 16 字节固定开销加字符串长度做饱和估算，作为是否触发 CTE spill 的阈值依据。
- `collect_physical_table_sources`、`result_set_node_has_derived_source`、`stale_source_profile`（第 161-240 行）：递归遍历 JOIN/派生查询，分别收集真实表源、检测派生表、汇总“存在 AS OF / 存在当前读”两个布尔量。
- `literal` 与 `is_scalar_count_non_null_constant`（第 243、248 行）：前者复用 `dml_runtime::Literal`；后者只接受单投影、非 DISTINCT、无聚合内排序的 COUNT，参数为空或唯一非 NULL 字面量。
- `execute_insert_select_table_source_with_outer`（第 358 行）：表源总入口。依次处理派生查询、从内到外搜索 CTE、系统表、临时/MDL 表、视图和普通扫描，并施加表名或别名限定。
- `execute_insert_select_join_with_outer`（第 614 行）：JOIN 主体；处理 LATERAL 右源、USING/NATURAL 合并列、歧义 marker、外连接补 NULL、等值 hash 快路和嵌套循环兜底。
- `visit_insert_select_source`（第 910 行）：对满足约束的 CROSS JOIN 逐左行访问，避免先物化完整笛卡尔积；右侧仍被物化。
- `execute_insert_select_set_list_with_outer`（第 992 行）：按 AST 分支顺序执行集合运算，并以行向量和计数表实现 DISTINCT/ALL 语义。
- `apply_insert_select_order_limit`（第 1070 行）：计算排序键，按 NULL、十进制数值或字符串排序，再解析 LIMIT/OFFSET 并调用统一 limit 执行逻辑。
- `execute_with_clause`、`execute_recursive_cte`（第 1143、1212 行）：安装/弹出 CTE scope；非递归 CTE 直接物化，递归 CTE 以 seed 和上一轮 delta 驱动迭代。
- `execute_insert_select_query_with_outer`、`execute_insert_select_query_body_with_outer`、`execute_insert_select_node_with_outer`（第 1419、1457、2065 行）：完整查询的校验入口、主体和 AST 动态分派入口。

本文件没有模块级常量、枚举、trait 或条件编译项；唯一静态量是 `RecursiveCteSpill::new` 内的 `AtomicU64 NEXT_SPILL_ID`。

## 执行流程

### 入口与表源

`runtime/query.rs` 的完整查询、子查询入口调用 `execute_insert_select_node_with_outer`；`runtime/explain_analyze.rs:433,456` 也直接调用 `execute_insert_select_query` 获取真实结果。节点分派只接受 `SelectStmt`、`SetOprStmt` 或 `SetOprSelectList`，其他节点明确报错。

对单个 `TableSource`，执行顺序是：若有 `QuerySource`，递归执行派生查询并加别名；否则按 `cte_scopes` 逆序查找同名 CTE；再尝试 information/performance/metrics/sys 虚拟表；最后解析本地临时表或 MDL 表。视图会重新 parse 已存 `CREATE VIEW` SQL、执行其 SELECT、校验并重命名输出列；普通表根据事务是否存在选择 `scan_latest_with_transaction_overlay` 或 `scan_registered_table`。

### JOIN 与集合运算

JOIN 先执行左源。派生子查询的 LATERAL 仍只允许作为 CROSS/INNER 的右源；PG 函数右源可省略 LATERAL，并支持 CROSS/INNER 与 LEFT，逐左行把该行传作 `outer`。无关联函数可作为 RIGHT 的右源；其他普通 JOIN 先执行右源。`insert_select_join_columns` 从 NATURAL 公共列或 USING 列得到合并键，`merge_insert_select_rows` 对重复非限定列放置歧义 marker，随后移除 USING/NATURAL 合并列的歧义。

简单且左右键类型一致的等值 ON 可构造右侧哈希表。MySQL 同排序规则的字符串键用排序权重作键，小数格式的数值通过 `MyDecimal::ToHashKey` 归并尾零位数不同的候选。ON 与 USING/NATURAL 条件全部通过 `insert_select_join_matches` 复核。LEFT/RIGHT 未匹配行由 `null_insert_select_row` 补 NULL；RIGHT JOIN 按右侧顺序缓存匹配结果。无 ORDER/LIMIT/DISTINCT/聚合/相关外层行等条件的 CROSS JOIN 可由 `visit_insert_select_source` 边访问边投影，以缩小峰值中间结果。

LIKE 与 ILIKE 投影收集实际来源字段，单源投影可使用正式表达式构建器，多源投影可按限定列名从连接行取值。

集合运算先取得第一分支列布局，后续分支必须同列数。UNION DISTINCT 用 `HashSet` 保留首个出现值；INTERSECT/EXCEPT ALL 用右侧行计数逐次消费；DISTINCT 变体另用集合去重。集合自身和外层 `SetOprStmt` 的 ORDER/LIMIT 在相应 AST 层分别执行。

### CTE

PostgreSQL 非递归 SELECT 先由 `pg_cte_free_relations` 按嵌套词法作用域计算主查询及其传递依赖，跳过未消费的定义（包括未消费的错误表达式）；名称与列绑定仍在执行前完成。MySQL 与递归路径保持原顺序。`execute_with_clause` 推入空 scope，按声明顺序物化所需 CTE，因此后续 CTE 可引用前序定义；列名列表会校验宽度并重命名普通列及字符串 marker。主体完成或失败后都会执行 cleanup failpoint 边界并弹出 scope。

递归 CTE 要求查询为集合运算且至少包含 seed 与一个递归成员。seed 执行后按显式列名重命名；UNION 而非 UNION ALL 时维护全局 `seen`。每轮只把上一轮 `delta` 安装为 CTE 当前值，执行所有递归分支，检查列数和仅允许 UNION/UNION ALL；空 delta 表示收敛。达到 `cte_max_recursion_depth` 则报错。

当全局 `EnableTmpStorageOnOOM` 开启，且 failpoint 强制或估算内存超过 `tidb_mem_quota_query` 时，历史结果被追加到真实临时文件，只保留本轮 delta 在内存中；收敛时重新读取历史行。磁盘峰值写入 `last_statement_disk_max`，`Drop` 最终删除文件。

### SELECT 主体

`execute_insert_select_query_with_outer` 先执行 `validate_only_full_group_by`，然后收集谓词统计并处理 WITH。主体先识别 TIDB_ROW_CHECKSUM 的严格 point/batch point-get 约束，再判定聚合、子查询和可流式 CROSS JOIN。

通用路径依次执行 FROM、合并 outer 行、WHERE、非聚合预排序/限制、GROUP BY 分组、窗口上下文、Projection、HAVING、聚合 ORDER/LIMIT、DISTINCT，最后在 DISTINCT 之后应用最终 LIMIT。`source_test.rs::distinct_is_applied_before_order_by_and_limit` 固定了普通与聚合查询中 DISTINCT 先于最终 LIMIT 的行为。

## 数据与状态

- 统一中间结果 `InsertSelectRows` 定义于 `runtime/query.rs`：`columns` 保持输出顺序，`rows` 是 `HashMap<String, Option<String>>`；SQL NULL 为 `None`，类型/歧义信息通过父模块的隐藏 marker 保存。
- `outer: Option<&HashMap<...>>` 表示相关子查询或 LATERAL 的外层行。本层列先写入，外层键只在缺失时补入，因此内层作用域会遮蔽外层同名列；歧义 marker 也有显式遮蔽检查。
- `ConcreteSessionInner::cte_scopes`（`runtime/session.rs:616`）是 `RefCell<Vec<HashMap<String, InsertSelectRows>>>`。嵌套查询逆序查找，符合内层优先的名称解析；scope 是语句级物化状态。
- `last_statement_disk_max: Cell<i64>` 记录递归 CTE 临时文件峰值，供 `DiskTrackerMaxConsumedForTest` 观察；`CTEStorageMapIsEmptyForTest` 检查语句结束后 scope 不残留条目。
- DISTINCT、集合运算和递归 UNION 的行身份均基于按 `columns` 顺序生成的 `Vec<Option<String>>`，避免 `HashMap` 迭代顺序影响结果。
- JOIN、排序、分组、DISTINCT 和一般集合运算通常在内存中全量物化；只有受限 CROSS JOIN visitor 和递归 CTE 历史行 spill 降低部分峰值内存。

## 依赖与调用关系

上游直接证据：

- `runtime/query.rs:772,1600`：相关子查询与完整查询通过 `execute_insert_select_node_with_outer` 进入本文件；`query.rs:1634,2716` 使用标量 COUNT 判定。
- `runtime/explain_analyze.rs:433,456`：EXPLAIN ANALYZE 的复杂路径调用 `execute_insert_select_query`。
- `runtime/dispatch.rs:264`、`control.rs`、`dml.rs`、`explain_select.rs`、`query.rs`、`system_query.rs` 和 `select_into.rs` 多处调用 `collect_physical_table_sources`；`query.rs` 还使用派生表和 stale-source 检测器。
- 本文件内部由节点分派递归进入派生表、集合分支、CTE seed/递归成员和嵌套 SELECT。

主要下游依赖：

- parser/AST：`astersql-parser-ast` 的 SELECT、JOIN、集合运算、CTE、表达式、ORDER/LIMIT 节点决定所有控制流；`parse` 用于系统表查询和视图定义重解析。
- 相邻 runtime：`query.rs` 提供 `InsertSelectRows`、表达式/窗口/聚合判断与求值、marker、limit 和 predicate；`relational_scan.rs`/`session.rs` 提供表扫描、事务 overlay 和会话状态；`dml_runtime::Literal` 解析字面量。
- metadata/variables：表与列来自 MDL/本地临时表；`astersql-sessionctx-vardef` 提供内存配额、临时存储开关和最大递归深度。
- 标准库资源：`HashMap`/`HashSet` 管理行与去重，`RefCell` 管理 scope，`AtomicU64` 生成 spill 文件名，`std::fs::File` 与 `Read/Write/Seek` 持久化历史行。
- `pkg/session/Cargo.toml` 明确依赖 parser、sessionctx、types、infoschema、planner/executor 相邻 crate、`rust_decimal`、`crc32fast` 和 test failpoint；`nextgen` feature 仅转发配置 feature，本文件无 `#[cfg]` 分支。

## 错误处理与边界

- 全部执行入口返回 `SessionResult`。IO、UTF-8、数值解析等错误被包装成含操作上下文的 `SessionError`；标量子查询多行错误由表达式层原样保留。
- 视图 SQL 必须能 parse 为 `CreateViewStmt`，且运行时输出宽度必须等于声明列数；CTE 显式列名和递归成员也必须与 seed 等宽。
- JOIN 缺左源、派生 LATERAL 用于非 CROSS/INNER、关联函数用于 RIGHT、流式 visitor 遇到非 CROSS/INNER、集合分支列数不等都会显式失败。USING/NATURAL 的 NULL 键不匹配，ON 使用 SQL predicate 语义。
- 递归 CTE 只接受 UNION/UNION ALL；缺 seed/递归项、最大深度为零或迭代未收敛均报错。seed/recursive panic 通过 recoverable failpoint 转成错误；cleanup panic 被捕获以避免锁/作用域清理路径中断。
- spill 格式以列数、NULL marker、字节长度和 UTF-8 payload 编码。截断的行头 EOF 被视为文件结束，但行内部截断、非法 UTF-8或超出地址空间均报错；文件创建冲突最多重试 16 次。
- TIDB_ROW_CHECKSUM 仅允许直接投影且必须是带主键点查/批点查；嵌套表达式、WHERE 中使用、无主键或非点查会被拒绝。
- ORDER BY 的非 NULL 值在双方都能解析为 `rust_decimal::Decimal` 时数值比较，否则字符串比较；该紧凑模型不等价于完整 MySQL 类型/排序规则系统，扩展时需防止扩大“已兼容”声明。

## 并发与资源生命周期

本文件不创建线程、异步任务或通道，查询解释执行在当前会话线程同步完成。`cte_scopes` 与 `last_statement_disk_max` 分别使用 `RefCell`/`Cell`，明确是会话内可变状态而非跨线程共享状态。

`execute_with_clause` 在调用主体前 push scope，并在闭包返回后 pop；正常结果和 `SessionResult::Err` 都经过 pop。递归每轮用上一轮 delta 替换同名 CTE，收敛后再安装完整结果，避免递归成员读取尚未完成的累计结果。

spill 文件以 `create_new` 防止覆盖既有路径，文件句柄随 `RecursiveCteSpill` 生命周期持有；离开函数（包括错误展开）时 `Drop` 尝试删除路径。删除错误被忽略，因此进程/权限异常下仍可能残留文件，这是当前明确的清理边界。原子 ID 采用 `Relaxed`，只用于同进程唯一命名，不承载数据同步语义。

JOIN/集合/排序/分组与结果向量由当前函数拥有，无共享锁。Go CTE 的 `resTbl`/`iterInTbl` 以锁协调多个 executor；Rust 紧凑 runtime 以单会话 scope 和同步物化取得行为对齐，并不复制其并行 executor 所有权模型。

## 与 Go 版本的对应关系

MySQL 悲观事务在完整查询路径中使用 WHERE 过滤后的源行和当前查询块的 `OF` 范围构造物理记录锁。仅收集直连基础表的匹配行，排除 CTE 结果、外连接补空行及临时表；批量加锁成功后登记实际锁表。

仓库没有 `pkg/session/runtime/source.go`，因此只能按可验证行为对照，不能声称结构一一对应。

- Rust `execute_recursive_cte` 的 `accumulated`/`delta` 对应 `pkg/executor/cte.go` 注释和 `cteProducer` 中的 `resTbl`/`iterInTbl`/`iterOutTbl`：每轮递归只读取上一轮输入，输出并入完整结果，再成为下一轮输入。
- Rust 使用与 Go 相同路径名的 `testCTESeedPanic`、`testCTERecursivePanic`、`testCTEStorageSpill`、`assertIterTableSpillToDisk` 和 `mock_cte_exec_panic_avoid_deadlock`；Go `computeSeedPart`/`computeRecursivePart` 也恢复 panic，`Close` 在存储锁边界测试 panic 后仍释放锁。
- Go `setupCTEStorageTracker` 让 chunk row container 在配额下 spill，并记录 memory/disk tracker；Rust 用 `recursive_cte_values_size`、全局临时存储开关和 `RecursiveCteSpill` 实现本运行时可验证的磁盘物化，记录 `last_statement_disk_max`。

## 扩展指南

- 新增表源种类：在 `execute_insert_select_table_source_with_outer` 接线，并同步检查限定名、视图/CTE 优先级、事务 overlay、结果字段推导和 `collect_physical_table_sources`。测试放在独立 `pkg/session/runtime/source_test.rs` 或 `pkg/session/runtime_test/*.rs`。
- 新增 JOIN 能力：保持 `insert_select_join_columns`、`merge_insert_select_rows`、NULL 扩展及歧义 marker 一致；hash 快路必须始终由完整 ON 复核。重点覆盖 NULL 键、重复列、LEFT/RIGHT、LATERAL 与 outer shadowing。
- 新增集合算子语义：以列序行向量定义相等性，并分别验证 DISTINCT 与 ALL 的重复计数；同步检查 AST 运算符索引和外层 ORDER/LIMIT。
- 修改 CTE：保持 scope 在错误路径也 pop、递归成员只读 delta、UNION DISTINCT 跨轮去重、列 marker 随重命名、spill 后完整历史可重建。应同步 Rust 独立测试和 `pkg/executor/test/cte/cte_test.go` 所表达的 Go 边界。
- 修改 SELECT 阶段：必须保留 SQL 次序，尤其 WHERE 在分组前、HAVING 在投影/聚合上下文、DISTINCT 在最终 LIMIT 前。扩展类型比较时同步审查 `runtime/query.rs` 的表达式类型和 marker。
- 性能风险集中在全量物化、非等值嵌套循环 JOIN、排序/分组/DISTINCT 和 spill 全量回读；正确性风险集中在列歧义、NULL/三值逻辑、相关外层遮蔽和 CTE 迭代；兼容风险集中在字符串化行模型、排序规则、错误文本和 Go pipeline 的顺序差异。


2026-10-24 PG整数转换：关系 SELECT 投影增加上下文时通过 SessionError::with_source 和 into_shared 保留原始 typed error，使 int4/int8 的 22003/22P02 身份可传递到协议层。

## JSON显式转换错误交接

SELECT投影及INSERT SELECT的求值错误若携带PgJsonCastError则直接传递，不用包含完整AST和值的调试上下文重写消息；保留SQLSTATE并避免回显JSON输入。由pg_json_test.rs的真实typed text参数非法输入及恢复断言覆盖SELECT通路。


## 2026-11-01 INT4 FROM 序列行源

普通函数源分支验证固定绑定、评估参数后调用 BuildInt4Series，消费 Chunk 并在正常/错误路径关闭。原关系查询继续负责投影/过滤/排序；函数源排除持久表扫描且走派生行源分派。零步长在执行时返回22023，NULL严格零行。现有关系查询可能物化结果，不声称完整portal流式支持。


## 2026-11-01 INT8序列边界终止

普通 FROM 函数源按已绑定字段选择 BuildInt8Series 或 BuildInt4Series。参数先精确解析 i64，INT4 分支保留 i32 范围检查，不经浮点中转。

## 关联函数行源

PG 的 FROM 函数沿现有逐外行 LATERAL 连接入口执行，函数可省略 LATERAL。参数从当前左行求值，每次调用独立 Open/Next/Close；LEFT 在 ON 无匹配或函数零行时用固定右侧列补 NULL，不更改函数自身零行语义。

隐式关联函数通过 `function_source_is_correlated` 排除旧的非关联 CROSS 流式路径；无关联函数保留原路径。RIGHT JOIN 仅拒绝实际含列引用的函数，分析阶段与执行阶段使用同一判定。

## 单SRF投影行扩展

单SRF投影在WHERE后按每外行复用既有函数行源完整耗尽，零行不输出该外行。内部专用列仅携带当前SRF值，不改变通配符字段；原投影负责重复标量和列名，排序/LIMIT处理展开后的行。现有关系入口仍物化结果，暂停/恢复由后续任务负责。


## 同层多SRF协调与位置门禁

直接投影的多个SRF对同一外行分别调用既有函数行源，按第n项组合到最长结果，短者补NULL；全部空时不发出外行，NULL数组元素仍计入长度。WHERE先于展开，排序与LIMIT作用于展开行；仍沿用物化关系入口，portal生命周期由后续任务覆盖。


## SRF暂停恢复与释放（任务29）

非阻塞PostgreSQL SRF SELECT通过`pg_srf_record_set`注册`PgSrfRows`：沿既有IntegerSeries/Int4Unnest的Open/Next/Close逐行推进，保存当前外行、FROM/LATERAL叶和同层投影叶；短者补NULL，WHERE在投影SRF之前，LIMIT/OFFSET在展开之后。LIMIT停止、错误、Close和耗尽释放所有叶；每次推进检查既有SQLKiller。排序/分组/窗口/DISTINCT/WITH及子查询等仍沿原物化路径；原SRF物化循环也检查取消。不新增SQL解释器或协议侧结果生成。

## PostgreSQL CTE 部分列别名

非递归 CTE 的 PG 列别名列表仅重命名前缀，尾列保持原名及类型；超长列表拒绝，MySQL 保持原有数量相等规则。共享执行与静态结果描述采用同一数量规则，覆盖入口为 `pg10_18_partial_cte_aliases` 和 `pg10_18_behavior`。

## PostgreSQL CTE 重复消费者错误身份

CTE 复用的 INSERT SELECT 行集投影保留已有 `pg_int4_error`，避免把运行期整数诊断转换成无类型字符串。消费者除零经协议返回 22012；行集作用域仍由 `execute_with_clause` 的结果退出路径释放。覆盖入口为 `pg10_19_repeated_cte_error_identity_and_cleanup` 和 `pg10_19_behavior`，不改变算术类型推断或物化策略。

PostgreSQL CTE 中函数、会话变量、行锁及 SELECT INTO 的求值资格未由本任务建立，执行前明确 0A000，不能把未消费的副作用静默忽略。此门槛不声明完整物化、volatile 次数或递归支持。


## 写入公共表搬移接线

写入CTE搬移的有界入口 `execute_pg_move_insert` 允许单个 DELETE RETURNING 生产者，以及可选的同源兄弟 SELECT；外层 INSERT SELECT 消费物化行集。整数返回行按既有 NULL 表示还原；未验证的其他来源、函数、子查询和写入形态在副作用前拒绝。两侧复用同一事务与 StageStatement/ReleaseStatement/CleanupStatement，自动提交只提交一次；显式事务失败撤销本语句暂存。`pg_has_write_cte` 从 SELECT/集合/UPDATE/DELETE 的 With 字段识别生产者，不能依赖 embedded CommonTableExpression 收到 Visitor::enter。

## 写入 CTE 同语句源视图（任务22）

`execute_pg_move_insert` 对 DELETE 加同源兄弟 SELECT 的有界 JOIN 在语句开始时物化真实事务可见源行。`pg_move_source_rows` 提供两分支共享的不可变视图，保留本事务先前写入；`PgMoveReadViewGuard` 在返回、错误和展开时清理视图。普通单生产者搬移沿用原路径。

验证覆盖由 `pg10_22_shared_statement_view` 与 `pg_dml_test::pg10_22_behavior` 提供，沿用批次21的两个相邻测试。前者观测两个分支使用相同非零视图身份，并验证本事务先前写入；后者以真实共享会话存储和TCP双连接检查NULL/零行、完整回读、COMMIT/ROLLBACK、描述/标签、参数重绑定与typed NULL、源端22012/目的端23505及E→25P02→Sync仍E→ROLLBACK恢复。非法无关源表在副作用前拒绝。测试隔离记录为REPEATABLE-READ；不由此推广全部隔离/并发语义。

局部行视图增加源表物化及克隆的内存成本；未测性能、RealTiKV、持久重启或独立PostgreSQL参考端差分。MySQL和原单生产者入口沿用原执行路径，测试不代表完整写入CTE支持。

## 写入 CTE 一次生产（任务23）

`execute_pg_move_insert` 同时允许单个 DELETE RETURNING 的两次引用，以显式内连接消费同一物化行集；不重复执行 DELETE，也不共享会被首消费者耗尽的游标。仅增加同名 CTE、无派生来源/函数/时态采样的有界连接，沿用原语句检查点与错误回滚。零消费者及无 RETURNING 的写入定义仍整体拒绝，不能跳过生产者后成功执行主语句。

`pg10_23_single_complete_producer` 在真实共享执行边界观测一次 DELETE 开始、一次完成与完整返回行数量，分别覆盖零行/两行和提交/回滚。`pg10_23_behavior` 使用真实 TCP 双连接验证重复消费、NULL、完整源/目的回读、Query/Extended、固定描述/主命令标签、portal 重复执行与新 Bind、源/目的失败恢复，以及未开放形态在副作用前拒绝。仅覆盖有界整数行集；不声明完整写入 CTE、RealTiKV、参考端差分或性能改进。

## 2026-11-06 列授权事实与查询（任务20）

完整关系执行器在实际SELECT入口调用pg_require_select_columns，与单表路径共享列授权，防止把函数调用/复杂查询切到full-query后绕过列读取边界。
