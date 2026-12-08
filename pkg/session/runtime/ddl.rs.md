# `pkg/session/runtime/ddl.rs`

## 文件定位

不实现 DDL owner/worker 本身，而是把解析后的 AST 转成元数据对象或 normal DDL action，执行会话变量、权限、现有数据和兼容性校验，再调用 `Domain`/`astersql-ddl` 的持久化接口。

## 核心职责

- 执行数据库、表、序列和表结构 DDL：`execute_create_database`、`execute_drop_database`、`execute_create_table`、`execute_drop_table`、`execute_rename_table_pairs`、`execute_create_sequence`、`execute_drop_sequence`、`execute_alter_table`、`execute_truncate_table`。
- 在提交元数据变更前实施 TiDB 兼容约束，包括字符集/排序规则、ENUM/SET 长度、AUTO_RANDOM、主键要求、向量列、外键、唯一索引、物化视图依赖、分区和 TTL 等检查。
- 在两种后端路径间接线：`persistent_actions_enabled()` 为真时通过 `submit_normal_action` 提交带 action type 和 JSON 参数的 owner 作业；否则调用 `Domain::ddl_*` 接口，并用运行时 DDL job/snapshot 模拟作业生命周期与回滚观察面。
- 在建表、截断和部分分区变更后执行 `pre_split_and_scatter`，并在本地运行时登记物理 region 数；在元数据变更后通过 `update_self_version_with_retry` 模拟节点 schema version 更新。
- 维护会话/进程内兼容状态，例如当前数据库、临时表、数据库选项、警告、region 计数以及本地临时表 auto ID；这些状态与 Domain 的共享 catalog 并存。

## 主要符号

- `has_explicit_region_split_config` / `should_pre_split_after_create`：识别表、索引或 `SHARD_ROW_ID_BITS + PRE_SPLIT_REGIONS` 的显式切分配置，并确保 Restore 启动模式不做预切分。
- `cleanup_truncated_partition_global_indexes`：直接 TRUNCATE PARTITION 在替换分区元数据前扫描旧分区行，复用正常 row codec 展开普通/多值全局索引项，按旧 physical ID 分批；每项在 DDL 事务内重读当前 value 并解码 owner，仅删除仍属于旧分区行的键。
- `ddl_system_table_id`：仅为 `mysql` 库中的系统表选择 `astersql_meta_metadef` 固定 ID；NextGen 特有的 masking policy 还受 `IsNextGen()` 约束。
- `validate_ddl_collation`、`validate_create_table_collations`、`ddl_collation_charset`：拒绝新排序规则模式不支持的 `_roman_ci`，并校验 database/table/column charset 与 collation 的对应关系。
- `auto_random_bits_from_definition`：解析 `AUTO_RANDOM` shard/range bits，要求 BIGINT、合法位数和至少 27 位可分配空间，并拒绝与 `AUTO_INCREMENT`、默认值共存。
- `MODIFY COLUMN` 将聚簇 BIGINT 自增主键改为 AUTO_RANDOM 时检查当前会话的 `tidb_allow_remove_auto_inc`，并将 shard bits 交给持久化 DDL job 或直接元数据入口。分配器水位由写入新表定义的事务迁移。
- `execute_create_table`：本文件最大的建表入口；处理 `CREATE TABLE LIKE`、临时表、元数据构造、表选项、索引/外键/向量约束、系统 ID、持久化、预切分和 schema version 更新。
- `execute_rename_table_pairs`：把有序 rename 链作为原子操作处理；normal DDL 模式分别使用 action 14（单表）或 47（多表），直接路径调用 `ddl_rename_tables`，保留物理 table ID。
- `validate_unique_index_rows`：发布 UNIQUE/PRIMARY 索引前扫描现有行；普通 UNIQUE 允许包含 NULL，PRIMARY KEY 遇到 NULL 报 1138，重复非 NULL key 报 1062。
- `execute_add_foreign_key` / `execute_drop_foreign_key`：验证现有子行、补建支持索引、更新 `FKInfo`；删除外键时故意保留支持索引。
- `execute_alter_table` / `ddl_should_analyze` / `execute_alter_table_inner`：外层完成跨表权限、通用校验、作业和可选 ANALYZE 生命周期；内层按 `AlterTableType` 执行具体元数据变更。
- `pre_split_and_scatter`、`update_self_version_with_retry`：分别负责物理 region 初始化和最多 10 次的 schema version 更新重试。
- `check_base_table_materialized_view_dependency_constraints`、`check_exchange_partition_materialized_view_constraints`、`check_embedding_column_dependencies`：集中保护物化视图、日志表和 EMBED_TEXT 生成列依赖。

所有 `execute_*` 方法均为 `pub(super)`，只向 `runtime` 父模块开放；校验辅助函数保持私有。文件没有自定义 struct、enum、trait、模块级业务常量或公开 crate API。

## 执行流程

63ec01b244 SQL 集成中的 writable-columns 契约：在物化视图上 ADD/CREATE expression index 必须在生成隐藏列之前返回 ddl:8200；普通索引仍可创建和删除。检查复用 CREATE INDEX 转换后的 ADD CONSTRAINT 入口，不增加新的 DDL 执行路径。

1. [`runtime/dispatch.rs`](dispatch.rs) 识别 DDL AST。除本地临时表创建外，若当前存在事务，先调用 `finish_transaction(true)` 执行 MySQL/TiDB 的 DDL 隐式提交语义；随后分派到本文件的对应 `execute_*` 方法。`CREATE/DROP INDEX` 会被转换为 ALTER TABLE 或直接落到相同的 Domain 元数据接口。
2. 各入口解析未限定 schema，通常以 `current_database()` 补齐，并先验证 database/table 是否存在、对象是否为 base table，以及权限、会话变量和语句选项。
3. `execute_create_table` 安装 planner expression factory，构造或复制 `TableInfo`，清零 LIKE 来源的 ID/allocator/foreign key 状态，处理本地临时表的进程内高位 ID；共享表则建立 runtime job，调用 `Domain::ddl_create_table`，执行预切分，更新 schema version，并记录 AUTO_RANDOM 可用空间提示。
4. `execute_alter_table` 先对 RENAME/EXCHANGE 执行源表和目标表的有序权限检查，验证 collation 和大行限制，然后建立 runtime job。`execute_alter_table_inner` 逐个匹配 `AlterTableType`：覆盖分区方式切换与增删/截断/重组/交换分区、列增改名删、索引增改名/可见性/删除、外键、TiFlash 副本、TTL、placement、storage class、auto ID 和 shard bits；不支持的分支明确返回“requires the full DDL session ABI”。成功且 `ddl_should_analyze` 为真时，外层再运行 `ANALYZE TABLE` 并更新 job detail。
   直接 `TRUNCATE PARTITION` 会先取得被替换定义的旧 physical ID；若表含全局索引，`cleanup_truncated_partition_global_indexes` 用 `encode_relational_index_entries` 展开每行的实际索引 KV（多值数组按去重后的每个元素展开，空数组无项，NULL 仍按索引编码规则处理），再按分区提交清理事务。事务对每个捕获键重新 `Get` 和 `DecodeIndexHandle`，通过 `global_index_handle_equal` 防止删除已由保留分区接管的同值键，之后才调用 `Domain::ddl_replace_partitions`。
5. `execute_drop_table` 先处理会话内 local temporary table 及其数据和 allocator。持久化路径在开启 `foreign_key_checks` 时用语句完整表名单预检并把子表排在父表前。每次等待当前 job 完成后触发 `afterDropTableObject`，再处理下一项。直接路径保存旧 `TableInfo` snapshot 后使用已有的批量元数据事务。`execute_truncate_table` 同样保存旧表 snapshot，替换表元数据后重新预切分。
6. `RuntimeDdlJobGuard::finish` 根据 `SessionResult` 收束作业；失败路径可借助已附加 snapshot 恢复或向管理语句暴露失败状态。直接元数据路径在需要时调用 `update_self_version_with_retry`，持久化 action 路径则由 DDL owner 接管。

## 数据与状态

删除当前库时同步清空运行时和规划器会话变量中的当前库。随后，查询块提示以当前库为空解析已限定库名的表。

- 输入数据以 `astersql_parser_ast` 的 `CreateTableStmt`、`AlterTableStmt`、`DropTableStmt` 等 AST 为主；持久化形态是 `astersql_meta_model::TableInfo`、`ColumnInfo`、`IndexInfo`、`FKInfo`、`TTLInfo` 和 `PolicyRefInfo`。
- `ConcreteSession.state` 使用 `RefCell` 管理会话状态：`current_warnings`、`databases`、`local_temporary_tables`、`local_temporary_auto_ids`、`foreign_key_checks`、`sql_require_primary_key`、`scatter_region`、snapshot database 可见性等。借用均限定在局部作用域，构造 metabuild context 后会显式 `drop(state)`，避免后续可变借用冲突。
- `domain` 是共享 `Arc`，提供 catalog 查询、DDL 元数据写入、auto ID、region splitter、cross-keyspace 记录和 privilege handle。`runtime_domain_id` 或 `Arc::as_ptr` 被用作进程内兼容 map 的隔离键。
- 共享 map 包括 `RUNTIME_DATABASES`、`RUNTIME_DATABASE_OPTIONS`、`RUNTIME_REGION_COUNTS`、`RUNTIME_PLACEMENT_POLICIES` 和全局 txn entry size 限制；锁中毒时多数 map 选择 `PoisonError::into_inner` 继续，region count 写入则使用 `expect`。
- DDL 作业状态由 `begin_runtime_ddl_job`、`attach_runtime_ddl_snapshot`、`update_runtime_ddl_detail` 和 `RuntimeDdlJobGuard` 管理。局部临时表不进入共享 InfoSchema/DDL job，而保存在 session extended state。

## 依赖与调用关系

上游主链是 `ConcreteSession::execute`/内部分派 -> [`runtime/dispatch.rs`](dispatch.rs) -> 本文件 `execute_*`。源码可直接确认 `dispatch.rs` 对 CREATE/ALTER/DROP/TRUNCATE/RENAME/DATABASE/SEQUENCE 的调用；RustCodeGraph 对这些 `pub(super)` 方法的 `callers` 查询返回空，属于当前索引的调用边缺失，不能解释为无调用者。

下游分为四类：

- AST/元数据构造：`astersql-parser-ast`、`astersql-meta-metabuild::NewContext`、`astersql-ddl::BuildTableInfoFromAST`。
- catalog 与持久化：`Domain::stats_table`/`table_by_name` 读取，`Domain::ddl_create_table`、`ddl_drop_tables`、`ddl_rename_tables`、`ddl_truncate_table`、`ddl_add_index`、`ddl_replace_foreign_keys`、各 partition/TTL/placement 接口写入。
- owner action 路径：[`runtime/normal_ddl_submit.rs`](normal_ddl_submit.rs) 的 `submit_normal_action` 接收 action type 与 Go ABI 形状的 JSON 参数。
- 物理/表达式能力：`astersql-ddl::split_region::split_table_regions`、`astersql-kv::WithInternalSourceType(...InternalTxnDDL)`、planner expression factory、generated-column/TTL/storage-class 检查器。

RustCodeGraph 的精确 `callees` 为 `execute_alter_table` 找到 `stats_table`、`InstallPlannerExpressionFactory`、`runtime_privilege_handle`、`begin_runtime_ddl_job`、`update_runtime_ddl_detail`、`ddl_should_analyze` 等边；为 `execute_drop_table` 找到 `ddl_drop_tables`、`stats_table`、`begin_runtime_ddl_job`、`attach_runtime_ddl_snapshot`、`session_error` 和 `update_self_version_with_retry` 等边。图查询对 `execute_create_table`/`execute_truncate_table` 的下游识别不完整，因此其余关系以源文件和 `dispatch.rs` 的直接调用为依据。

## 错误处理与边界

`ALTER TABLE ... ADD PRIMARY KEY ... WHERE` 在查找表或提交 DDL job 前返回 `ErrUnsupportedAddPartialIndex`，保留语句的部分索引条件来执行拒绝判断。

- 所有入口返回 `SessionResult<()>`，下游错误通常经 `session_error("操作上下文", error)` 包装；兼容错误直接构造带 TiDB/MySQL error code 的 `SessionError`，例如 unknown database、重复表、非法 AUTO_RANDOM、外键 1452、主键要求 3750 和不支持 DDL 8200。
- `IF EXISTS`/`IF NOT EXISTS` 并非一律静默：建表已存在和删表不存在会按语义写入 Note/Warning；无保护条件时返回错误。空当前数据库且引用未限定名称时返回 1046。
- `CREATE TABLE LIKE` 不复制 allocator 水位、foreign keys 或物理 ID；temporary table 还拒绝 partition、placement、auto_random 和预切分等不兼容属性。
- 唯一索引校验以字符串拼接现有行值形成检测 key，属于此运行时的兼容实现；表达式 UNIQUE key 若未物化会拒绝，而不是猜测执行表达式。
- 分区全局索引清理只处理扫描时可见且属于目标 physical ID 的行；key 已不存在时跳过，当前 owner 已变化时保留，读取/解码/删除或提交错误均中止 TRUNCATE。清理以旧分区为提交批次，不能把“捕获旧键”直接等同于删除资格。
- ALTER TABLE 只支持 `execute_alter_table_inner` 明确列出的 `AlterTableType`。未覆盖类型返回完整 ABI 未实现错误；`CACHE/NOCACHE` 在 mock runtime 中接受但没有异步 cache population 副作用，文档不能据此宣称完整生产缓存流程已移植。
- failpoint 覆盖建表回滚、owner version 等待、schema version 更新、truncate version 错误、外键检查和 analyze 阶段；它们是测试/故障注入边界，不是正常分支。

## 并发与资源生命周期

- 会话内部用 `RefCell`，假设 `ConcreteSession` 的可变状态由当前会话串行访问；跨会话/Domain 状态通过 `Mutex` map、原子 ID 和 `Arc<Domain>` 协调。
- 本地临时表 ID 由 `NEXT_RUNTIME_LOCAL_TEMPORARY_TABLE_ID.fetch_add(..., Ordering::AcqRel)` 分配；region split 全局开关按 `SeqCst` 读取；测试用 RAII reset guard 在退出时恢复开关。
- runtime DDL job 在变更前创建 guard，结果无论成功失败都传给 `finish`；DROP/TRUNCATE 在写入前附加旧表 snapshot。扩展新失败点时必须维持“建立 job -> 附 snapshot（若需回滚）-> 变更 -> finish”的顺序。
- 多分区全局索引清理每个 physical ID 使用独立 `RunInNewTxn(..., retryable = true)` DDL 事务；分区批次之间的 `mockDMLExecution` 测试钩子允许并发 DML 接管某个唯一元素键。下一批删除前必须重读 value 中的 authoritative partition ID/handle，事务冲突由 KV 重试边界处理。
- `pre_split_and_scatter` 对 temporary table 和 Restore 模式提前返回；region splitter 调用完成后才登记 `RUNTIME_REGION_COUNTS`。表级/索引级 split policy 取最大 `Regions`，否则以最多 20 位的 `PreSplitRegions` 计算 `1 << bits`，避免不受控位移。
- `update_self_version_with_retry` 是同步且有界的 10 次循环，没有 sleep 或后台任务；耗尽后返回错误。真正的异步 DDL owner 生命周期位于下游 DDL 子系统，不在本文件实现。

## 与 Go 版本的对应关系

- 来源 `adee1920e108895992f4877d2b718b821f1060a4` 的 Go `BackfillData` 改为按 `GenIndexKVIter` 展开的每个 MV 元素记录 key/value，并在删除前检查当前 global-index owner。Rust 直接 runtime 不复刻完整 DDL worker/schema-state 机，而在现有 `execute_alter_table_inner` TRUNCATE PARTITION 分支复用 `encode_relational_index_entries` 得到等价逐元素 KV，按分区事务重读 owner 后删除；普通全局索引走同一路径。`pkg/table/index.rs::PeekIndexedValues` 单独保持 Go generator 的可观察当前项与错误不推进契约。
- Go 测试可在 DeleteOnly 状态直接插入接管行；精简 Rust runtime 没有该中间 schema state，集成测试在两个清理批次间用真实 DELETE+INSERT 形成同一个“捕获的旧 element-7 键已归 surviving partition”状态，再验证清理保留新 owner。该局部测试接线不扩大为完整 DDL 状态机移植。
- 来源 `4150cef7a280246667f8bf0b97c6cd53bcd09f56` 原测试的 ALTER COLUMN SET DEFAULT 使用既有 `BuildColumnInfoFromAST` 验证默认值，再经 `Domain::ddl_modify_column` 发布持久化元数据。只替换当前默认值及表达式标记，保留原始默认值、类型、ID、索引及其他列属性；DROP DEFAULT 仍由既有入口决定。本提交未新增DDL状态机。

两者的架构边界不同：Go `pkg/ddl/executor.go` 直接处于完整 DDL executor/owner 体系；Rust 文件还承担 mock/runtime catalog、局部临时表和运行时作业快照的兼容接线，并在 `persistent_actions_enabled()` 下把 Go action type 参数序列化后交给 normal DDL owner。

已确认的限制包括：部分 ALTER 类型明确要求 full DDL session ABI，CACHE/NOCACHE 无完整异步实现，schema version retry 是同步模拟。

## 扩展指南

- 新增一种 DDL 语句时，先在 [`runtime/dispatch.rs`](dispatch.rs) 补充 AST 分派与隐式提交判定，再在本文件增加会话校验和执行入口；若属于 ALTER，优先扩展 `execute_alter_table_inner` 的精确 `AlterTableType` 分支。
- 若下游支持 persistent action，必须同步 [`runtime/normal_ddl_submit.rs`](normal_ddl_submit.rs) 所需的 action type/参数 ABI，并与 Go `model.Job` 参数形状逐字段核对；不要仅在直接 `Domain::ddl_*` 路径实现，否则两种运行模式行为会分叉。
- 任何会改变多个表的操作都应先完成全部权限、存在性和依赖校验，再以一个 owner transaction/job 提交；RENAME 链和 EXCHANGE PARTITION 是现成范例。
- 会改变物理 table/partition ID 的操作应评估 snapshot、auto ID、region split/scatter、cross-keyspace 记录和 schema version 更新；失败后必须保证 `RuntimeDdlJobGuard` 收束。
- 回归测试应继续放在独立的 [`pkg/session/runtime/ddl_test.rs`](ddl_test.rs)，不能内嵌到生产源文件；还应按行为补充邻近 session runtime 测试。涉及 Go 对齐时同步核对 `pkg/ddl/*_test.go` 的原始边界，但不要为了文档或单一增量递归补齐整个 DDL 子系统。
- 兼容风险集中在 error code/message、IF EXISTS warning、权限访问顺序和 action JSON ABI；性能风险集中在 `scan_registered_table` 的全表唯一/外键校验、分区批量变更和同步预切分。

PG新建表设置PostgreSQLNumericText并保留AST numeric precision及scale，避免MySQL默认化；CREATE LIKE沿用源表编码标记，不自动改写历史表。

### 2026-10-26 浮点文本持久化（任务20）

新建PG表在现有元数据构造处开启PostgreSQLFloatText标记，不迁移旧表。

### 2026-10-26 varchar 字符长度（任务22）

共享 `pg_varchar` 按 Unicode 标量计数；显式 CAST 裁剪，赋值仅允许额外 U+0020，类型长度域为 1..10485760。沿已有 FieldType 文本身份及错误源传递，保留 MySQL 路径。回归见 `pg_extended_test::pg_scalar_22`、`builtin_cast_test::pg_scalar_22_formal_varchar` 和 `relational_value_test::pg_scalar_22_varchar_relational`。

### 2026-10-26 定长文本（任务23）

PG CHAR 声明保留 OID1042 与字符长度；默认 CHAR 长度1，显式长度复用 1..10485760 校验，不修改 MySQL 路径。


### 0766a90d52 限定前置接线

NextGen、MySQL、dist task、已有persistent service、普通非唯一非列存索引进入持久化任务；PostgreSQL和其他类型保留既有路径。

依据：来源Go ingest错误分类/NextGen重试与原自动恢复测试，以及用户明确授权的限定前置执行链。限定生产链已通过持久化 SQL/DXF/MVCC 恢复回归；真实集群部署仍需独立验证。

## 验证依据

`adee1920e10` 对齐的定向证据包括：`TestGlobalIndexTruncatePartitionMVIndexKeepTakeoverEntry` 覆盖多分区批次间 element-7 接管、旧 element-8 可复用、重复接管键仍冲突、空数组、NULL、重复数组元素、复合 MV 与普通全局索引，并以 `ADMIN CHECK TABLE` 验证索引一致性；`test_backfill_data_commit_adee192` 验证同一旧行展开项可分别得到“保留新 owner/删除旧 owner”决策；table generator 独立测试验证 peek 与 key/value 错误不推进。

`cargo test -p astersql-session --features nextgen --lib port_0766a90d52_ -- --test-threads=1`：2通过、0忽略，覆盖运行中真实重试/无暂停、并发DML、自动恢复与索引结果，以及启动前回滚的索引归属保护。Ready另含fmt检查、make lint及NextGen二进制构建；PG六组与无本任务基线逐失败名称比较无新增失败。

### FIRST/LAST interval 的局部执行接线

ALTER的AddLastPartition/DropFirstPartition调用DDL的alter_interval_partition_definitions得到独立定义，FIRST保留NULL前缀及端点分区，LAST新增定义走现有Domain::ddl_replace_partitions真实元数据事务。整个过程中不改AST、PartitionNames或query字符串，因此成功/失败均保留请求；不依赖query文本重写。该接线对应Go d1f1bd2b2a14cdd7bee196fb51c019e7784683a7 DropTablePartition和BuildAddedPartitionInfo的请求所有权增量。原SQL数据可见性由既有分区物理路由维护。完整原测试意图仍须以任务记录中的回归验收，不把该说明当作完成证据。


## 2026-11-02 命名约束仲裁

PG CREATE TABLE 在原始声明 AST 尚可用时，将显式约束名称写入真实支撑索引或主键表元数据；复用既有建表持久化。独立 CREATE UNIQUE INDEX 路径不写声明来源，未给旧目录按名称回填。

CREATE TABLE LIKE 的现有复制路径清除源表声明身份，复制的索引不能凭源表约束名参与命名仲裁；不改其既有索引复制算法。

PG 空表创建的索引在原子创建中登记 PostgreSQLBuildComplete；PG ADD INDEX 在 backfill_relational_index 成功后再通过 ddl_complete_postgresql_index 登记。物理回填前发布的原生 StatePublic 不再单独构成 PG valid/ready 的证据。MySQL 路径不新增完成登记写入。

## PostgreSQL CHECK / NOT NULL metadata

PG CREATE TABLE binds supported CHECK syntax to persistent column IDs before publication and captures NOT NULL names/generations. ALTER COLUMN preserves the last generation while nullable and advances it when reasserting NOT NULL after validating stored rows.


## 表授权（目录任务19）

PG普通表创建把owner和默认表ACL存入同一TableInfo；原生CREATE LIKE清除PG ACL。已支持TRUNCATE路径读取共享表TRUNCATE权限后执行，未另建DDL worker或backfill。

## 2026-11-06 列授权事实与查询（任务20）

新PG表初始化PostgreSQLColumnAcls为空map，native CREATE LIKE清除该PG来源。列默认NULL与历史未知来源不混用。

## 类型USAGE（任务22）

PostgreSQL CREATE TABLE沿原声明验证入口，用FieldType的真实PG类型OID查询共享USAGE权限；数组依元素类型检查。权限失败在分配和发布表元数据之前42501，旧ACL缺源0A000。读取已有列或显式cast不新增类型USAGE门禁，与PG18一致。MySQL路径不变。

## PostgreSQL CREATE 初始目录行 XID（2026-11-13）

普通持久 PG CREATE 在本地临时表分支返回后，通过共享 `pg_transaction_xid()` 取得写者实际 PG XID，将关系、可见列、索引关系与声明约束的独立版本写入 `TableInfo.PostgreSQLCatalogRowVersions`。列/索引局部 ID 已由既有建表器分配，表 ID 由 canonical 发布分配，版本集合因此随所属表获得稳定外层身份。约束键复用现有验证事实身份，handle 主键沿用 `-1`，初始世代为 1。

该字段随原有 `stage_create_table` 或 `ddl_create_table` 序列化，不另开元数据写入事务。显式事务内两表共用 XID；其他会话只见提交事实，回滚或 session Drop 一并丢弃待发布版本。保留公开 PG 入口的事务 DDL 门禁及内部普通表限制，不为临时表、分区表、identity/sequence、CREATE LIKE 或 CREATE SELECT 认证版本。精确测试为 `cargo test -p astersql-server --lib pg_catalog_test::cat60_row_creation -- --exact --nocapture --test-threads=1`，运行前须按任务领取共享 Cargo 槽位。

CREATE LIKE 的模型复制边界会先清空来源行版本；只有准入的 PG CREATE 分支重新记录新事实，native LIKE 不继承源表 XID。


## 2026-11-13 目录行更新粒度

Ordinary PG column rename carries the writer PG XID into the canonical column replacement, changing only its existing attribute version. Successful synchronous ordinary ADD INDEX certifies its independent initial relation version in the build-completion publication. Public transaction-block DDL capability gates are unchanged.


## PostgreSQL C/UTF8 varchar 比较声明

`execute_create_table` 从 `pg_database_facts` 读取目标数据库的持久 `PgDatabaseLocale::Utf8C`。该事实来自 `DdlMetadataService::create_database_owned` 在数据库身份事务中写入的 `PgDatabasePolicy.locale=utf8_c`，不是从默认MySQL collation或目录OID推断。对该数据库中未显式指定其他表/列collation的PG varchar（OID1043），建表原子发布 `FieldType` 的 utf8mb4/utf8mb4_0900_bin：现有 derivedBinCollator 的比较和键保留UTF8字节及尾空格，与参考C/UTF8 varchar一致。历史/native库locale未知时不补造，bpchar和显式collation仍沿原声明。

索引写入、同步回填及范围游标均经 `runtime_value_to_datum` 消费这个持久列规则；Domain重载后继续从同一列模型恢复，不依赖会话或全局默认。未增加数据库locale产品选项或放开pg_opclass等注册门禁。行为测试为 `pg_catalog_test::cat60_varchar_index_order`，包含两种编码模式、真实非owner、混合键和回填/更新/重载。

Standalone PostgreSQL CREATE SEQUENCE records its initial relation version with the statement writer XID. PostgreSQL CREATE TABLE with identity passes one writer XID to canonical creation for all internal sequences. Those sequences get their own initial relation versions when their physical identities are assigned. The ordinary table attribute and index certification rules remain separate.
