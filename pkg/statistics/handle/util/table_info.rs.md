# `pkg/statistics/handle/util/table_info.rs`

## 文件定位

位于 statistics handle 与 InfoSchema 之间，负责把物理 ID（普通表或分区）解析为父表元数据。通用查找保持无状态；初始化统计和 delta dump 使用绑定单个 InfoSchema 快照的 `SnapshotTableInfoGetter`。

## 核心职责

1. 用 `PartitionDefinition`、`TableMeta`、`TableItem` 描述查找所需的最小元数据。
2. 用 `InfoSchema` trait 抽象 V1/V2、表/分区查找与分区表枚举能力。
3. 用 `TableInfoGetter` 提供普通的完整表元数据查找。
4. 用 `SnapshotTableInfoGetter` 在构造时固定一个 InfoSchema：V1 首次需要分区反查时构建一次分区到父表映射，V2 使用自身的分区索引。

这对应 Go 提交 `249288e17a4f649d41fc15fb807d2104f95ae7c5`：删除共享 getter 中会跨 schema 版本重建的可变 init-stats 缓存，改为每个快照拥有独立、只读的分区映射。

Go 提交 `71a1f5b473426f76e2406d2e4c44159d995edbad` 进一步把 InfoSchema V1 的建图从构造期推迟到 `ParentTableID` 首次使用；只查询普通表 ID 的调用不再扫描全部分区表。

## 主要符号

- `PartitionDefinition { id, name }`：最小分区描述。
- `TableMeta { id, schema_name, table_name, partitions }`：父表元数据，以 `Arc` 返回。
- `TableItem { id, schema_name, table_name }`：只含身份和名称的轻量条目。
- `InfoSchema: Send + Sync`：提供 `table_by_id`、`find_table_by_partition_id`、`table_id_by_partition_id`、两类 table-item 查找和 `partitioned_tables`。`table_id_by_partition_id` 默认复用完整分区查找，V2 实现可覆盖为索引查询。
- `TableInfoGetter` / `CachedTableInfoGetter`：保留通用完整元数据查找契约；具体实现已无缓存状态，名称为兼容现有公开 API 保留。
- `SnapshotTableInfoGetter<'a>`：持有一个 `&dyn InfoSchema`、`is_v2` 标志和 V1 专用 `OnceLock<HashMap<partition_id, table_id>>`；映射初始化后只读。
- `build_partition_id_to_table_id`：遍历当前快照中的分区表并构建映射。
- `new_table_info_getter`：返回通用 getter 的 `Arc<dyn TableInfoGetter>`。

## 执行流程

通用 `CachedTableInfoGetter::table_info_by_id` 先按表 ID 查询，失败后让 InfoSchema 按分区 ID 返回父表。它不维护版本或分区缓存。

`SnapshotTableInfoGetter::new` 只读取 `is_v2` 并创建空的 `OnceLock`，V1/V2 都不在构造期建图。之后：

1. `parent_table_id` 在 V1 通过 `OnceLock::get_or_init` 首次遍历 `partitioned_tables`，随后查本地映射；V2 直接调用 `table_id_by_partition_id`。
2. `table_info_by_id` 和 `table_item_by_id` 都先尝试普通表 ID；命中时不触碰映射，未命中时才经 `parent_table_id` 得到父表 ID，再按父表 ID 查询。
3. V1 快照路径不会调用 `find_table_by_partition_id`、`table_id_by_partition_id` 或 `table_item_by_partition_id`，避免每个分区触发全表扫描。

## 数据与状态

快照 getter 的唯一内部可变状态是 `partition_to_table` 的一次性初始化。它初始为空，第一次 V1 父表反查后保存只读映射；不比较 schema version、不重建，也不会被另一个 InfoSchema 实例复用。父表对象和轻量条目仍从所绑定的 InfoSchema 查询，因此映射只缓存整数身份，不复制完整表结构。

`HashMap::insert` 对重复分区 ID 后写覆盖；代码依赖上游物理 ID 全局唯一。未知表、未知分区和映射到已不可见父表都返回 `None`。

## 依赖与调用关系

`pkg/statistics/handle/util/lib.rs` 公开重导出本模块；`types/interfaces.rs` 继续把 `TableInfoGetter` 纳入统计句柄接口。Rust bootstrap 的简化模型使用自己的 `BootstrapTableInfoSnapshot` 保存同一提交要求的“单次初始化只看一个快照”语义；生产 Go 的 bootstrap 和 usage 直接使用本文件对应的 Go `SnapshotTableInfoGetter`。

当前 Rust 直接行为验证位于 `util_test.rs::TestSnapshotTableInfoGetterAvoidsV1PartitionScan`：fake V1 InfoSchema 让逐分区 table-ID/table-item 入口直接 panic，并对全表扫描计数；测试验证普通表查询后计数为 0，分区与未知 ID 查询共享同一张映射且最终只构建 1 次。

## 错误处理与边界

所有查找以 `Option` 表达缺失，不区分对象删除、未知 ID 或父表查找失败。trait 方法没有 I/O 错误通道；未来若接入可失败数据源，需要整体升级契约，不能吞掉错误。

V2 的默认 `table_id_by_partition_id` 会调用完整分区查找；真实 V2 后端应覆盖为索引实现。V1 构造为常数成本；首次直接调用 `parent_table_id`，或首次让完整表/轻量条目查询回退到父表反查时，建图成本与分区数量线性相关，之后每次父表解析为哈希查询。

## 并发与资源生命周期

`InfoSchema` 和通用 `TableInfoGetter` 要求 `Send + Sync`。`SnapshotTableInfoGetter` 通过 `OnceLock` 保证并发首次访问只初始化一次，之后只读；它可在其 InfoSchema 引用生命周期内并发使用，没有后台任务或显式关闭。每个新 schema 快照必须新建 getter，禁止把旧 getter 延长到另一个版本使用。

## 与 Go 版本的对应关系

Go 与 Rust 都遵循以下提交增量：

- 通用 `TableInfoGetter` 不再承担 init-stats 专用缓存职责；
- 每个 InfoSchema 快照独立构造 snapshot getter；
- V1 只在首次需要父表反查时遍历一次分区表，普通表查询跳过建图，V2 使用分区索引；
- `ParentTableID`、完整表和轻量 table-item 查找共享同一物理 ID 解析规则。

Rust 使用本地 DTO/trait，Go 使用真实 `infoschema.InfoSchema`、`table.Table` 和 `infoschema.TableItem`；Rust 尚未把该本地 util 类型直接接到生产 Domain，因此不能用 util 单测替代生产集成证据。

## 扩展指南

- 新的快照敏感调用者应在一次操作开始时构造一个 `SnapshotTableInfoGetter`，贯穿该操作复用，不要恢复跨快照共享的可变缓存。
- 新增 InfoSchema V2 实现时覆盖 `table_id_by_partition_id`，并为“不遍历全部分区表”增加测试。
- 修改建图数据源或物理 ID 规则时，同步核对 Go `table_info.go`、bootstrap 与 usage 的消费者。
- Rust 测试继续放在独立 `util_test.rs` 或新的 `*_test.rs`，不要嵌入生产源文件。
