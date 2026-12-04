# `dumpling/export/dump.rs`

## 文件定位

所以本文件既负责把静态配置初始化成一次 `Dumper` 会话，也负责把库表元数据转换为 writer 可消费的任务。

## 核心职责

1. `NewDumper` 校验并调整配置，建立可取消上下文、metrics、进度状态及外部资源，再按固定步骤初始化日志、存储、HTTP、数据库、服务端信息、一致性模式和 session 参数。
2. `Dumper::Dump` 建立一致性控制器，准备导出对象和列投影，记录全局元数据，生产 schema/data 任务，并用 writer 写入外部存储。
3. `dumpDatabases`、`dumpWholeTableDirectly`、`dumpSQL` 与 `newTaskTableData` 把 placement policy、数据库、表、视图、序列及自定义 SQL 转换为 `TaskEnum`。
4. `prepareTableListToDump*`、`dumpTableMeta` 和列投影函数负责确定对象清单、可写列、查询字段、列类型和投影后的建表 SQL。
5. `updateServiceSafePoint`、`updateKeyspaceGCBarrier` 与 `runGCProtectionUpdater` 提供 GC 保护点的续租、重试、取消和清理循环。
6. `Close` 集中取消会话并回收 HTTP、PD、数据库和 metrics 注册。

SQL 来源负责一致性控制与元数据连接；服务来源使用外部服务管理的快照。两者共用 writer 池、任务取消、进度和全局元数据。

## 主要符号

- `Dumper`：一次导出会话的状态聚合体。`tctx`/`cancel` 管取消与日志，`conf: Arc<Config>` 保存配置快照，`db`、`ext_storage`、`http`、`pd_client` 是外部句柄，`metrics`、`speedRecorder`、`status`、`totalTables` 保存共享统计。
- `NewDumper(Config) -> Result<Dumper>`：公开构造入口。先执行 `buildTLSConfig`、`validateSpecifiedSQL`、`adjustFileFormat`、`validateIncludeGeneratedColumns`，再通过 `runSteps` 顺序运行十个初始化步骤；任一步骤的 `Err` 都立即终止。
- `Dumper::{L, Close, Dump}`：分别暴露 logger、幂等式回收资源、执行完整导出。`Close` 通过 `Option::take` 防止同一句柄被重复关闭。
- `Dumper::{dumpDatabases, dumpWholeTableDirectly, dumpSQL, newTaskTableData}`：任务生产 API。普通对象生成 metadata/data 任务；`--sql` 生成名为 `result` 的匿名表和单个数据 chunk。
- `canRebuildConn`：编码 consistency 与 `TransactionalConsistency` 的连接重建矩阵。
- `runSteps` 及 `initLogger`、`createExternalStore`、`startHTTPService`、`openSQLDB`、`detectServerInfo`、`resolveAutoConsistency`、`validateResolveAutoConsistency`、`tidbResolveKeyspaceMetaForGC`、`tidbSetPDClientForGC`、`setSessionParam`：构造阶段的顺序步骤。`startHTTPService` 将非法地址视为致命错误，但端口占用等启动错误只记录 warning。
- `setDefaultSessionParams`：TiDB、含 TiKV 且版本不低于 6.2.0 时，用 `entry(...).or_insert("ON")` 默认打开 `tidb_enable_paging`，不覆盖用户值。
- `getListTableTypeByConf`、`prepareTableListToDump`/`prepareTableListToDumpInner`：选择表枚举方法并更新 `Config.Tables`。SQL 模式直接返回；显式表模式只调用 `filterTables`；普通模式枚举数据库及允许的 base/view/sequence 后再过滤。
- `dumpTableMeta`、`getColumnTypes`：构造 `tableMeta`。它优先复用缓存的 `columnProjection`，按对象类型读取 CREATE SQL，并对 TiDB 尝试探测隐式 row ID；该探测失败被忽略。
- `adjustDatabaseCollation`、`adjustTableCollation`：保留的排序规则兼容钩子；当前无论模式如何都原样返回 SQL，不能据此宣称已实现 Go 的 collation 重写。
- `PDSecurityOption`、`firstNonEmpty`、`pdSecurityOptionForGC`、`parseClusterSSLFlags`、`tidbResolveKeyspaceMetaForGC`：GC/PD 配置辅助。证书路径优先使用 `ClusterSSL*`，否则回落到通用 `Security`；`parseClusterSSLFlags` 仍透传；keyspace 解析和客户端选择已经进入构造主链。
- `updateServiceSafePoint`、`updateKeyspaceGCBarrier`、`runGCProtectionUpdater`：以唯一 ID 更新 service safepoint 或 keyspace barrier。保护时间戳为 `snapshot_ts.saturating_sub(1)` 的等价分支，取消时执行清理。
- `columnProjection`：缓存原始列类型、选中列类型、SELECT 字段和可选投影 schema SQL。
- `prepareColumnProjection`、`buildColumnProjection`：按库表生成投影；需要输出 schema 且确实过滤列时，通过 `schema_projection` 解析/恢复 CREATE TABLE，并在所有 schema 建立后统一校验外键父表。
- `columnNamesToSelectFields`、`tableSourceColumnNames`、`tableSourceColumnTypes`、`GetPrimaryKeyAndColumnTypes`：字段引用和索引规划辅助函数；主键类型映射基于源列而非过滤后的选中列。

## 执行流程

1. `NewDumper` 校验配置并初始化日志和存储。SQL 来源在探测服务端类型后解析 `auto`。MySQL 和 MariaDB 取得独立连接，并为 `FLUSH TABLES WITH READ LOCK` 启动单独的 5 秒期限。探测成功选择 `flush`，超时或执行错误选择 `lock`，由后续一致性控制器执行 `LOCK TABLES`。服务模式跳过 SQL 连接、PD 和一致性初始化。
2. `Dumper::Dump` 建立进度守卫和子上下文，按配置选择来源。
3. SQL 来源建立锁与元数据连接，初始化每个 writer 的读取连接，然后按事务一致性配置释放锁并准备列投影。服务来源先校验快照元数据和投影，再建立无 SQL 连接的 writer。
4. 生产者向任务通道写入导出任务。writer 失败时取消子上下文；生产失败时取消所有 writer。统一回收连接和任务后才返回。
5. 写入和生产均成功时，记录完成时间并写入全局元数据。

## 数据与状态

`Dumper` 新增 `tidb_keyspace_name: String`、`tidb_keyspace_id: u32`、`tidb_use_keyspace_gc: bool`，初始为空、0、false。`progressView` 复制这三个值，但不共享 PD 句柄；标志为 true 只证明初始化选择了 keyspace GC，不证明真实 GC 续租服务已经启动。

`Config` 以 `Arc` 共享，但初始化和准备阶段需要修改时使用 `clone_for_mutate()` 生成副本，再整体替换 `Dumper.conf`。这避免了内部可变引用跨 writer/回调共享，也意味着持有旧 `Arc<Config>` 的局部变量只看到替换前快照；例如 `dumpDatabases` 开始时明确克隆当前配置。

`Config.Tables` 是数据库名到 `Vec<TableInfo>` 的映射，是表数统计、任务生产和列投影的共同事实源。`Config.columnProjection` 以 `(database, table)` 为键缓存 `columnProjection`；当启用了 column filter 而缓存缺项时，`dumpTableMeta` 必须报错，不能临时按已经可能变化的 filter 重算。相关测试专门验证修改 filter 后仍使用已缓存投影。

`columnProjection.sourceTypes` 保留完整可写源列，`selectedTypes` 仅保留过滤后的列；前者供主键/索引类型判断，后者决定导出列和 writer schema。无需显式字段、没有删列且未启用 `CompleteInsert` 时 `selectField` 为 `*`，否则用反引号转义后的字段列表。

`metrics.totalChunks` 在 `newTaskTableData` 中增加；data task 完成时增加 `finishedTablesCounter` 和 `completedChunks`。当前实现把每个 data task 都当作完成表回调，虽然整表直出通常只有一个 chunk，但未来引入多 chunk 时必须重新检查“任务完成”和“表完成”的区别。

`totalTables`、`metrics.progressReady` 与 chunk 计数使用 `SeqCst` 原子顺序。`status`、`speedRecorder` 使用 `Arc<Mutex<_>>`，writer 回调捕获独立的 metrics `Arc`。外部资源用 `Option` 表示初始化阶段和已关闭状态。

## 依赖与调用关系

上游主链为 `dumpling/cmd/dumpling/main.rs::run_with_factory → export::NewDumper → Dumper::Dump → Dumper::Close`。RustCodeGraph 将目标文件标记为被 `dump_test.rs` 和 `prepare_test.rs` 使用；精确路径搜索还确认 CLI 的 `DumpSession for Dumper` 显式转发这三个方法。

`NewDumper` 的配置校验来自 `config.rs`，logger/context 来自三个 dumpling 基础 crate，存储创建来自 `Config::createExternalStorage`，HTTP 服务来自 `http_handler.rs`，数据库/连接来自 `stubs.rs` 与 `conn.rs`，server 探测和表/schema 查询来自 `sql.rs`。

`Dump` 向下依赖：

- `consistency.rs` 的 `NewConsistencyController`、`Setup`、`TearDown`；
- `metadata.rs` 的 `newGlobalMetadata`、record/write 方法；
- `prepare.rs` 的数据库与表清单准备；
- `schema_projection.rs` 的 schema 解析、投影恢复和外键验证；
- `task.rs` 的各类 `NewTask*` 构造器与 `TaskEnum`；
- `ir.rs`/`ir_impl.rs` 的 `TableMeta`、`TableDataIR`、`tableMeta`、`newTableData`；
- `writer.rs` 的 `NewWriter`、回调和 `handleTask`；
- `status.rs`/`metrics.rs` 的表数、进度和计数器。

需要注意 RustCodeGraph 对 `Dumper::Dump` 的同名查询同时返回 Go 和 Rust 候选，且一次无文件限定的 `callers NewDumper` 未在 30 秒内返回；本文对上游 Rust 边采用 `dumpling/**/*.rs` 的精确路径搜索消歧，没有把 Go 调用边当作 Rust 事实。

## 错误处理与边界

元数据成功路径显式调用 `rows.Close()?`；Next/Scan 提前失败不会执行这条显式 Close，不能将其描述为所有路径都显式释放。初始化 `runSteps` 失败通过 `?` 返回，未在此处增加统一的 `Dumper::Close` 回滚；正常会话仍由 Close 依次取消、停 HTTP、关 PD、关 DB、注销指标。

- 构造前配置校验、初始化步骤、表清单、column projection、任务生产和 writer 处理使用 `Result` 与 `?` 快速失败。
- 自动一致性探测取连接失败时返回初始化错误。只有取连接成功后的 FTWRL 执行错误会记录 warning 并降级。
- `Dump` 在 `db` 或 `ext_storage` 未初始化时分别返回 `db not open`、`no storage`，而不是 panic；但 `detectServerInfo` 对 `d.db` 使用 `unwrap`，其安全性依赖 `runSteps` 中 `openSQLDB` 固定先执行这一不变量。
- 全局元数据读取失败、HTTP 非非法地址的启动失败、TiDB 隐式 row ID 探测失败和 consistency teardown 失败属于降级/最佳努力路径；其中前两者与 teardown 会记录 warning，row ID 探测失败只退化成 `false`。
- `dumpSQL` 忽略 channel send 的错误，而普通任务发送会返回 `task channel closed`。若未来让消费者并发启动或提前退出，应统一该错误语义。
- column filter 与 SQL 的冲突在 `Dump` 运行时再次验证，防止调用方绕过 CLI 直接构造或修改 `Config`。
- 有活动列过滤、需要输出 schema 且包含 view 时明确拒绝，因为当前 schema projection 不能安全重写 view；非 base 对象的 projection 为空。
- 过滤后没有可写列的精确行为由 `column_filter` 与测试共同约束：仅生成列且无过滤时允许空 projection；活动过滤选不到可写列时报错。
- `getColumnTypes` 使用 `LIMIT 1` 读取 driver column metadata，即便没有数据行也必须保留类型信息；闭包失败时清空临时向量。
- GC updater 每周期最多尝试 11 次，失败间隔为 10ms，周期为 `max(ttl/2, 1s)`；它不把持续更新失败返回给主线程，只能通过 context 取消退出。`ttl <= 0` 仍会被钳制为 1 秒周期，但 keyspace 路径的 `Duration::from_secs(ttl as u64)` 对负值没有业务校验，调用方必须保证 TTL 非负。

## 并发与资源生命周期

SQL Writer 的尝试间重连由 `dump_sql_source` 接线。各实例共享一致性控制器，重建连接前检查锁连接状态，并按初始策略建立导出连接。旧连接由 Writer 在获得替代连接后关闭。

`Dumper` 创建一个统一取消域。`Close` 先调用 cancel，再停止 HTTP、关闭 PD client、关闭 DB，最后注销 metrics；各 `Option::take` 让重复 `Close` 不会重复操作已取走的句柄。CLI 即使 `Dump` 失败也会调用 `Close`。

自动一致性探测的期限只覆盖 FTWRL。探测结束后仍在同一连接尝试 `UNLOCK TABLES`，然后关闭该连接。

GC 保护函数本身是阻塞循环，预期由调用方放入后台线程/任务；`dump_test.rs` 用 `thread::spawn` 验证这一用法。循环在更新重试和等待周期中都频繁检查 `tctx.Done()`，取消后先执行删除 safepoint/barrier 的 cleanup，再退出。唯一 ID 由前缀和当前纳秒时间组成，避免多个导出会话覆盖同一保护记录。

任务通道虽然是 MPSC，但当前 `Dump` 先同步调用 `dumpDatabases`，待 producer 返回后才进入 `rx.recv()` 消费。标准库 channel 是无界的，因此不会在生产阶段阻塞；代价是大量任务可全部驻留内存。writer 也只有一个，和 Go 的 `conf.Threads` 个 writer + errgroup 并发模型不同。

进度记录器在任务生产前启动，writer 循环结束后停止。错误路径上 `?` 可能在显式 `progress.stop()` 前返回；其最终清理能力取决于 `startLogProgress` 返回句柄的 `Drop` 实现，本文未把该点宣称为已验证。数据库连接大多以显式 `Close` 回收，部分 close 错误被有意忽略以保留主错误。

## 与 Go 版本的对应关系

已确认的主要差异如下：

- Rust `NewDumper` 已串联 keyspace 元数据解析与 `tidbSetPDClientForGC`，但尚未接入 Go 的 `tidbGetSnapshot`、`tidbStartGCSavepointUpdateService`。Rust PD 选择没有 Go 的最低版本守卫和 classical 集群 PD 发现，`stubs.rs::PdClient::new_keyspace` 仅保存 endpoints/API context，不建立真实 PD 连接。
- 自动一致性探测和回退顺序对应 Go `fb788661ec1935b5417f8e7e03f4343740fb7e27`。Rust 的行为测试通过脚本化 SQL 连接验证期限、解锁和后续锁表。当前 `openDB` 返回内存 DB，真实 MySQL 和 MariaDB 的连接、执行及取消有待接入驱动。
- Go `validateResolveAutoConsistency` 只检查 snapshot 参数与 consistency 的组合；Rust还直接拒绝非 TiDB 的 snapshot consistency。
- Go `prepareTableListToDump` 针对 TiDB、sequence 能力和显式表分别选择/更新元数据；Rust 使用较简单的 consistency 选择，并在 `SpecifiedTables` 分支只过滤既有表。
- Rust 使用无界任务通道、多 Writer 和整表单 chunk 的 SQL 扫描。Go 重连后的全局位点刷新仍是独立的行为差异。Rust 的 `adjustDatabaseCollation` 和 `adjustTableCollation` 仍是空操作。
- Go 的 GC 重试等待为 1 秒并使用带超时的 cleanup context；Rust重试仅 sleep 10ms，cleanup 同步最佳努力执行。
- Rust 已额外接入独立的 `schema_projection` Rust 模块来完成投影 schema 的解析与恢复，其外部行为由 Rust 测试对照 Go 语义，而不是简单字符串删列。

因此维护时应以 Go 为行为基准，但不能假设 Go 文件中的所有分支已经在 Rust 主链可达；文档中的“当前支持”只以 Rust 源码和 Rust 测试为准。

## 扩展指南

- 扩展构造阶段：新增 `fn(&mut Dumper) -> Result<()>` 步骤并放入 `NewDumper` 的明确顺序位置；若步骤取得外部句柄，同时扩展 `Dumper` 字段和 `Close`。同步更新 `dump_test.rs` 或初始化校验所在的 `prepare_test.rs`。
- 补齐 PD/snapshot/GC 接线：优先对照 Go 的四个连续步骤，而不是只从 `setSessionParam` 启动 updater；必须测试 classical/keyspace 集群、显式 `--pd`、snapshot 获取失败、取消 cleanup 和 `Close` 的顺序。
- 引入多 writer 或分块：修改 `Dump`、`dumpDatabases`、`dumpWholeTableDirectly` 与 writer 回调；必须改为边生产边消费或明确通道容量策略，并纠正“每个 chunk 都增加 finished table”的统计。同步独立的 `writer_test.rs`、`writer_serial_test.rs`、`status_test.rs`，不要把测试写入本文件。
- 增加新对象类型：在 `TableType` 列举、`prepareTableListToDumpInner` 的允许类型、`dumpDatabases` 的 match、对应 `TaskEnum`/writer 处理及 schema 查询处成组接入，保持 metadata 先于 data 的顺序。
- 调整列过滤/schema projection：集中修改 `buildColumnProjection`、`prepareColumnProjection`、`dumpTableMeta` 和 `schema_projection.rs`；保持源列/选中列分离、全量 schema 后再验外键、缓存缺项即报错三个不变量。优先扩展 `dump_test.rs` 中 `column_projection_*` 独立测试。
- 实现 collation 兼容：不能只改两个 `adjust*Collation` 钩子，还需把调用接回 schema 生成主链，并对照 Go parser AST 变换；需要覆盖数据库、表、列已有/缺省 charset/collation 和解析失败。
- 改变公开 helper 时要注意 crate 的 `include!` 单包结构：这些 `pub fn` 可能被同 crate 任意实现文件和测试直接引用。先用带文件限定的 RustCodeGraph 查询或 `rg` 消歧，再改签名。
- 性能风险集中在无界任务积压、逐表 `SHOW`/`SELECT ... LIMIT 1`、schema parser 全量解析以及原子/锁更新；正确性风险集中在 consistency 生命周期、投影后约束、生成列和 GC 保护清理。
