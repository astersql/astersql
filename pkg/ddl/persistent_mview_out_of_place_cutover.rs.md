# `pkg/ddl/persistent_mview_out_of_place_cutover.rs`

## 文件定位

将 shadow table 复制成提升对象：继承旧 MV 的名称、注释和 `MaterializedView` 定义，清除 `MaterializedViewShadow` 标记；再删除旧表、更新相关表、生成 schema version/diff、发通知并结束 job。

## 核心职责

`step(context, job)` 的职责是把一次 out-of-place 刷新的多个持久状态作为一个 DDL cutover 推进：

1. 解码并验证 `RefreshMaterializedViewCompleteOutOfPlaceCutoverArgs`，拒绝表 ID、构建 TSO、revision 或对象类型不匹配的陈旧/畸形任务。
2. 读取旧 MV、shadow table、唯一基表及可选 MLog，并验证它们之间的引用关系。
3. 把基表 `MaterializedViewBase.MViewIDs` 和 MLog `DependentMViewIDs` 中的旧 MV ID 替换为 shadow ID，同时去重。
4. 通过 `JobExecutionContext::migrate_mview_refresh_info` 把 `mysql.tidb_mview_refresh_info` 的主键及刷新进度迁到新 ID。
5. 将 shadow table 复制成提升对象：继承旧 MV 的名称、注释和 `MaterializedView` 定义，清除 `MaterializedViewShadow` 标记；再删除旧表、更新相关表、生成 schema version/diff、发通知并结束 job。

这是 job-based DDL 的单步执行器，不是 metadata-only 的前端捷径。它没有逐阶段的 `delete-only/write-only/reorg/public` 状态机；成功时直接以 `SchemaState::Public` 完成。数据构建已在切换前完成，本文件自身不扫描或回填用户数据。

## 主要符号

- `cancel(job: &mut Job, message: impl ToString) -> String`：把 `job.state` 设置为 `JobState::Cancelled`，并把错误归一成字符串。解码错误、刷新信息迁移错误会走此路径。
- `invalid(job: &mut Job, detail: &str) -> String`：在取消 job 的同时，为本模块的校验错误添加 `[ddl:8204]refresh materialized view complete OUT OF PLACE cutover:` 前缀。
- `validate_cutover_args`、`validate_old_materialized_view`、`validate_shadow_table`：把参数、旧 MV 与 shadow 的校验拆成生产入口实际调用的分支。每个分支返回独立原因；revision 冲突同时报告 expected/got，单基表限制报告实际数量。
- `replace_materialized_view_id(ids, old_id, new_id) -> (Vec<i64>, bool)`：按原顺序遍历 ID；把每个 `old_id` 替换成 `new_id`，用 `HashSet` 保留首次出现值并删除重复项。布尔值只表示是否见过旧 ID，即使输入本来已有新 ID也不会误报“已替换”。
- `rewrite_materialized_view_base(table, old_id, new_id) -> Result<(), String>`：要求 `table.MaterializedViewBase` 存在，调用上述替换函数，并要求旧 ID 确实出现在 `MViewIDs` 中；成功后写回去重后的列表。
- `step(context: &mut dyn JobExecutionContext, job: &mut Job) -> Result<i64, String>`：唯一公开运行入口；返回新 schema version，成功时将 job 完结为 `Done/Public`。

`step` 使用的关键外部数据类型来自 `astersql-meta-model`：`Job`、`JobState`、`SchemaState`、`TableInfo` 和 `RefreshMaterializedViewCompleteOutOfPlaceCutoverArgs`；持久元数据操作由 `astersql-meta::TransactionMutator` 提供。这两个 crate 以及 `astersql-ddl-notifier` 都是 `pkg/ddl/Cargo.toml` 的直接依赖。

## 执行流程

63ec01b244 的 revision-CAS 回归同时覆盖旧 ordinary-index 发布器未推进 Revision 的情况：在 worker 的同一事务内比较旧 MV 与构建前 shadow 的索引元数据，拒绝并发索引 DDL，避免在 SQL 刷新入口做非原子的预检查。

1. `GetRefreshMaterializedViewCompleteOutOfPlaceCutoverArgs(job)` 解码参数。`validate_cutover_args` 分别拒绝旧 ID 与 job 不匹配、shadow ID 等于旧 ID、`BuildReadTSO == 0`，避免把不同故障压成同一个错误。
2. 第一个 `context.with_transaction` 读取同一 schema 下的旧 MV 和 shadow table。旧对象必须有 `MaterializedView`，且当前实现只允许恰好一个 `BaseTableIDs`；如果参数携带 `ExpectedOldMViewRevision`，它必须等于旧对象的 `Revision`，冲突错误携带两侧数值。
3. shadow 必须处于 `Public`，必须以 `MaterializedViewShadow.SourceMViewID == OldMViewID` 指向旧 MV，并且不能已经是 MV、MLog、普通 View 或 Sequence；缺 shadow metadata、来源不符、类型不符和状态不符各自返回独立原因。
4. 第二个 `with_transaction` 读取唯一基表；若基表的 `MaterializedViewBase.MLogID` 非零，再读取 MLog。随后必须在基表的 `MViewIDs` 中把旧 ID 改成 shadow ID。
5. 若读取到了 MLog，则其 `MaterializedViewLog.BaseTableID` 必须匹配基表。只有 `DependentMViewIDs` 实际包含旧 ID时才更新并保留该 MLog 进入最终写集合；否则丢弃本地 `log`，不写它。
6. `migrate_mview_refresh_info(&args)` 校验刷新行仍处于调用者预期的 `LAST_SUCCESS_READ_TSO`，把主键改为 shadow ID，并写入 `BuildReadTSO`、完成时间以及可选的下一刷新时间。实际实现位于 `pkg/session/runtime/system_session.rs`。
7. shadow 副本继承旧 MV 的 `Name`、`Comment` 和 `MaterializedView`，并清空 `MaterializedViewShadow`。
8. 最后一个 `with_transaction` 删除旧表及其 auto IDs，更新提升后的表、基表和必要的 MLog，生成 schema version，再调用 `TransactionMutator::set_mview_cutover_schema_diff`。diff 以 shadow ID 为新 `table_id`、旧 MV ID 为 `old_table_id`，并把基表/MLog 加入受影响对象以促使 InfoSchema 失效重载。
9. `persistent_actions::async_notify_event` 发布同时携带新、旧完整 `TableInfo` 的 `NewMViewRefreshOutOfPlaceCutoverEvent`。只有通知成功后，`finish_table_job(Done, Public, version, promoted)` 才将提升对象写入 job history 信息并返回 version。

## 数据与状态

输入参数的完整持久契约定义在 `pkg/meta/model/job_args.rs::RefreshMaterializedViewCompleteOutOfPlaceCutoverArgs`：旧/新 ID、构建读 TSO、可选旧 revision、预期的刷新 TSO（含 NULL 标志）、可选下一刷新时间及是否更新该时间。前端 Go 入口 `pkg/ddl/materialized_view.go::RefreshMaterializedViewCompleteOutOfPlaceCutover` 构造动作 92 的 job，并把旧 MV ID同时放入 `job.TableID`。

切换维护以下关系：旧 MV 的 `MaterializedView.BaseTableIDs` 必须恰有一个元素；基表的 `MaterializedViewBase.MViewIDs` 必须包含旧 ID；可选 MLog 的 `BaseTableID` 必须指回基表，而它的 `DependentMViewIDs` 仅在包含旧 ID时改写。列表改写既替换全部旧 ID，也消除替换后与既有新 ID发生的重复，并保留首次出现顺序。

job 在任何参数/元数据校验失败时变为 `Cancelled`；成功时变为 `Done`，schema state 是 `Public`。本文件不维护可恢复的中间枚举状态。`affected` 仅收集基表 ID 和实际改写的 MLog ID，供 schema diff 使相关缓存失效；提升对象自身以及旧→新映射由 diff 的主字段和首个 affected option 表达。

## 依赖与调用关系

上游主链为：Go DDL executor 构造 `ActionMViewRefreshOutOfPlaceCutover` job → owner/worker 执行持久动作 → `pkg/ddl/persistent_actions.rs::step` → 本文件 `step`。RustCodeGraph 对目标文件的 `node --file` 显示直接使用者为 `pkg/ddl/persistent_actions.rs`、独立测试和 `pkg/session/runtime/system_session.rs`；源码搜索确认实际分派边在 `persistent_actions.rs`。

下游依赖包括：

- `TransactionMutator::{get_table, drop_table_and_auto_ids, update_table, gen_schema_version, set_mview_cutover_schema_diff}`，负责 KV 元数据读写和 schema diff。
- `JobExecutionContext::{with_transaction, migrate_mview_refresh_info}`；生产上下文的刷新行迁移实现在 `pkg/session/runtime/system_session.rs`。
- `persistent_actions::async_notify_event` 和 `astersql_ddl_notifier::NewMViewRefreshOutOfPlaceCutoverEvent`，向订阅者提供新旧对象。
- `Job::finish_table_job`，记录完成状态、version 和最终 `TableInfo`。
- `pkg/ddl/delete_range.rs`，在已完成 job 的后处理阶段按 `OldMViewID` 回收旧物理表范围。

该切换还依赖 InfoSchema 消费 schema diff 的语义；`pkg/meta/reader.rs::set_mview_cutover_schema_diff` 明确编码旧 ID→shadow ID 和相关基表/MLog 的 invalidation，而不是只发布一个普通单表更新。

## 错误处理与边界

可预期的无效输入均返回 `Err(String)` 并取消 job，包括：参数解码失败；ID/TSO 不合法；旧 MV、shadow 或基表不存在；旧对象不是单基表 MV；revision 已过期；shadow 类型、来源或状态不符；基表反向引用缺失；MLog 元数据类型或基表引用错误；刷新调度行缺失/陈旧；元事务或通知失败。

1a51a486316 的错误维护增量在 Rust 中保留具体上下文：旧 revision 冲突为 `expected <n> but got <n>`；单基表限制带实际数量；shadow 的物理类型、metadata、来源和 schema state 不再共用 `invalid shadow table metadata`。这些字符串先经 `invalid` 添加 8204 前缀，因此仍保持原错误分类边界。

`ExpectedOldMViewRevision` 和预期 `LAST_SUCCESS_READ_TSO` 是两个乐观并发防线：前者防止用过期定义提升 shadow，后者防止覆盖较新的刷新进度。`BuildReadTSO == 0` 被视为非法，避免发布没有有效读快照的构建结果。

当前 Rust 边界与 Go 版本并非完全相同，扩展时不能忽略：

- 基表指向非零 MLog ID但 `get_table` 返回 `None` 时，Rust 会把 `log` 留空并继续；Go 的 `getTableInfoAndCancelNonExistJob` 会报错。这是当前 Rust 较宽松的缺失对象处理。
- Rust 对空 `MViewIDs` 返回“old materialized view id is missing”，Go 把 nil/空元数据都归为“base table materialized view metadata missing”。
- Rust 大多压成带 8204 前缀的字符串；Go 同一路径还会保留 `ErrWrongObject`、对象不存在等结构化错误类别。
- Rust 生产上下文当前通过 SQL `UPDATE mysql.tidb_mview_refresh_info` 迁移刷新行；Go 的对应实现明确改用 table API，理由是让刷新行与剩余 cutover 元数据保持同一 DDL transaction。是否具备完全相同的回滚原子性，不能仅由本文件证明，属于需要重点回归的兼容风险。

## 并发与资源生命周期

本文件不创建线程、异步任务、channel、锁或显式共享可变状态；`HashSet`、`Vec`、克隆的 `TableInfo` 都是单次调用的局部值。并发正确性主要来自持久 job 串行推进、revision/刷新 TSO 的陈旧检查以及底层 transaction。

三个 `with_transaction` 回调分别承担初始对象读取、基表/MLog 读取和最终元数据写入。刷新行迁移位于这些回调之外，通过同一 `JobExecutionContext` 的 session 执行；trait 注释要求实现者“不得独立提交”，但本文件无法单独证明生产实现跨这些调用的原子事务边界。任何在迁移刷新行之后、job 完成之前的错误都必须保证可重试或回滚；Go 集成测试专门覆盖迁移后失败、通知失败和提交前失败的回滚行为。

成功时旧 MV 元数据和 auto IDs 被删除，新 MV/基表/可选 MLog 与 schema diff 被写入，通知事件在 `finish_table_job` 之前发布。旧表物理 KV 不在此处同步删除，而由完成 job 派生的 delete-range 生命周期处理。因此新增失败点或外部副作用时，应特别检查“事件失败是否回滚”和“历史 job 是否仍足以触发旧 ID GC”。

## 与 Go 版本的对应关系

Go 实现还显式设置各 `TableInfo.UpdateTS`、用 `repairTableOrViewWithCheck` 更新表。63ec01b244 的迁移回归补齐 migrate-refresh-info 后、发布事件处及提交前的三个原 Go fault point；这些注入点返回取消错误，由既有 worker 事务统一回滚。Go 的 `migrateMViewRefreshInfoForOutOfPlaceCutover` 使用 table API 原地维护四列系统表；Rust 的 session 实现使用同一 worker 事务中的 SELECT/UPDATE SQL。以上实现差异应通过持久元数据、刷新信息、通知事件和告警的回归断言验证，而不能仅由编译结果宣称完全等价。

Rust 独立测试覆盖 ID 替换/去重、基表改写错误、事件携带新旧元数据、动作分派，以及 1a51a486316 的参数/revision/基表数量/shadow 状态错误；仍不覆盖完整 `step` 的事务与失败恢复。

## 扩展指南

新增 cutover 元数据时，优先在 `step` 的验证区建立不变量，再在最终写事务中更新对象，并把会影响 InfoSchema 的额外表 ID加入 `affected`；同步检查 `pkg/meta/reader.rs::set_mview_cutover_schema_diff`、Go 的 `SetSchemaDiffForMViewRefreshOutOfPlaceCutover` 和 `pkg/infoschema` 的 diff 消费逻辑。不要只更新提升表而漏掉基表/MLog 的反向引用。

扩展 job 参数必须同时维护 Rust/Go 的 `RefreshMaterializedViewCompleteOutOfPlaceCutoverArgs` 序列化兼容、job 提交入口和旧 job 解码测试。新增外部资源或系统表写入时，必须明确它与最终元数据写入是否同事务、错误后如何回滚、重试是否幂等；尤其应消除或证明当前 SQL 刷新行迁移与 Go table API 的原子性差异。

测试应继续放在独立文件：纯 helper/分派测试扩展 `pkg/ddl/persistent_mview_out_of_place_cutover_test.rs`；完整事务、failpoint、InfoSchema 和 GC 行为应对照并扩展 `pkg/ddl/tests/materializedview/materialized_view_basic_test.go` 或新增同目录独立 Rust 测试文件。建议优先补齐：缺失 MLog、错误类型兼容、revision/刷新 TSO 竞争、通知失败回滚、schema diff affected options、旧 ID delete-range。

性能方面，列表替换是线性遍历并使用与唯一 ID 数量同阶的 `HashSet`；通常列表很小。更值得关注的是多次元数据读取和 SQL 系统表访问的事务往返。优化时不能用减少校验或拆分独立提交换取吞吐，否则会破坏 cutover 的原子发布语义。
