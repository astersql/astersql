# `pkg/planner/core/operator/physicalop/physical_merge_join.rs`

## 文件定位

Rust 的 `GetMergeJoin` 从 `LogicalJoin` 构造单个节点。`GetMergeJoinCandidates` 负责规范规划路径中利用孩子现有顺序的候选枚举及属性匹配，强制归并仍由规划器的 hint 路径处理。

## 核心职责

- `PhysicalMergeJoin` 表示需要两侧输入按连接键有序的二元物理连接节点；`Desc` 记录归并方向，`CompareFuncs` 为每个已物化左连接键保存一个比较函数槽位。
- `GetMergeJoin` 将 `LogicalJoin` 的左右单侧条件、其他条件和可识别的“列 op 列”等值条件克隆到 `BasePhysicalJoin`，并依据左键类型建立比较函数。
- `GetMergeJoinCandidates` 使用左右孩子的可用顺序枚举候选。候选通过连接键检查且要求统一方向的非空排序时，才提取连接函数依赖，用于跳过前导常量键。
- `BuildMergeJoinPlan` 提供以显式左右键和连接类型创建最小计划骨架的入口；它填入两个整数 `1` 作为默认值，并建立比较器。
- `Init`、`Clone`、`Attach2Task`、`GetPlanCostVer1/2` 把该具体节点接入公共物理计划基础设施。
- `ExplainInfo`/`ExplainNormalizedInfo` 生成稳定的计划说明；`MemoryUsage` 估算节点自身内存；`ResolveIndices` 把连接键、条件和输出列绑定到孩子 schema 的实际下标。
- 四个 crate 内辅助函数分别处理最长有序键前缀、未用等值条件迁移、按偏移重排以及“允许跳过前导常量键”的排序兼容判断。

本文件不负责读取数据、维护运行时游标或执行归并循环。注释所述“线性扫描合并匹配行”是该物理算子的执行语义前提，实际执行由后续执行器消费计划完成。

## 主要符号

- `pub struct PhysicalMergeJoin`：唯一核心类型。
  - `BasePhysicalJoin: BasePhysicalJoin` 保存 `JoinType`、左右连接键、左右单侧条件、其他条件、默认值以及 `PhysicalSchemaProducer`/`BasePhysicalPlan`。
  - `Desc: bool` 表示按连接键降序归并；构造函数默认 `false`，上游属性枚举可再设置。
  - `CompareFuncs: Vec<crate::JoinCompareFunc>` 与物化连接键一一对应，并在克隆及计划缓存快照中保留。
- `pub fn GetMergeJoin(&LogicalJoin, PhysicalSchemaProducer) -> PhysicalMergeJoin`：公开构造入口。它克隆表达式；只接受能下转为 `ScalarFunction` 且 `ExtractColumnsFromColOpCol` 能提取出左右列的等值条件。
- `GetMergeJoinCandidates` 接受可变逻辑连接及父物理属性，返回可以复用孩子顺序的候选。`try_to_get_child_req_prop` 延迟调用常量列提供者，并构造两个孩子的根任务排序属性。
- `pub fn ShouldSkipHashJoin(bool, bool) -> bool`：两个开关做逻辑或；分别代表“偏好不使用 Hash Join”和“会话禁用 Hash Join”。
- `pub fn BuildMergeJoinPlan(ContextRef, JoinType, Vec<Column>, Vec<Column>) -> PhysicalMergeJoin`：显式键构造入口；Go 注释说明其当前主要供测试使用，Rust 本身未限制调用可见性。
- `PhysicalMergeJoin::Init`：用 `NewBasePhysicalPlan(ctx, "MergeJoin", offset)` 替换节点基计划并写入统计信息。
- `Clone`：通过 `BasePhysicalJoin::CloneWithSelf` 克隆基类，原样复制 `Desc`，共享克隆 `CompareFuncs` 中的 `Arc` 比较函数；错误以 `expression::Error` 返回。
- `Attach2Task`：委托 `base::PhysicalPlan::attach_to_task`。
- `GetCost`：当前本地简化值为非负化后的左右数值之和。级联规划的 `BinaryJoinCostPlan` 会调用它；主计划代价路径另在 `pkg/planner/core/plan_cost_ver1.rs` 对 `PlanKind::MergeJoin` 使用按行数与 CPU 因子计算的模型。
- `GetPlanCostVer1` / `GetPlanCostVer2`：转发到嵌入的 `BasePhysicalPlan` 缓存/计算接口，而非在本文件复刻 Go 的专用 utilfuncp 回调。
- `ExplainInfo` / `ExplainNormalizedInfo` / 私有 `explain`：输出连接类型、非内连接的左侧节点、左右键及三类条件；归一化版本避免具体列显示。
- `MemoryUsage`：基类占用加 `CompareFuncs` 的 Vec 头部、容量对应的函数槽位以及一个布尔量。
- `ResolveIndices`：本文件最重要的可失败变换，详见执行流程。
- `find_max_prefix_len`：求多个候选键序列与目标键序列的最大共同前缀长度。
- `move_equal_to_other_conditions`：保留原 `other` 顺序，再追加未被偏移集合使用的 `equal` 条件，且对所有表达式调用 `CloneExpr`。
- `reorder_by_offsets<T: Clone>`：先按 `offsets` 指定顺序复制元素，再按原顺序追加未选元素。
- `is_sort_prop_compatible_with_join_keys`：顺序消费所需排序项；连接键中只有位于下一个匹配项之前且已证明为常量的键可以跳过。

本文件没有模块级常量、trait 定义或条件编译项；测试模块的 `#[cfg(test)]` 声明位于 `lib.rs`，测试逻辑独立保存在 `physical_merge_join_test.rs`。

## 执行流程

典型的计划构造链如下：

1. 规范寻优在通用枚举后调用 `GetMergeJoinCandidates`。该入口优先使用子计划已准备的列序列。有排序要求或连接涉及公共句柄表时，缺少已准备序列的一侧可以从直接 DataSource 的访问路径读取有序属性。旧 cascades 和独立节点构造路径仍可直接调用 `GetMergeJoin`。
2. `GetMergeJoin` 用逻辑连接类型创建 `BasePhysicalJoin`，深克隆左右单侧条件和其他条件，再逐个检查等值条件。只有可识别为“列与列运算”的标量函数才生成左右键；未识别条件不会在此自动转入 `OtherConditions`。
3. 对每个左连接键，从 `RetType` 通过 `ranger::chunk::GetCompareFunc` 取得比较器并包装为 `Arc`。随后节点以升序默认值返回。
4. `Init` 安装带上下文、类型名、查询块偏移及统计信息的 `BasePhysicalPlan`。上游再设置孩子、孩子所需属性或 `Desc`。
5. 代价选择阶段可以经 `GetCost` 或通用 `GetPlanCostVer1/2` 查询节点代价；任务构造阶段由 `Attach2Task` 把节点挂到两个子任务之上。`pkg/planner/core/task.rs` 另有按 `PlanKind::MergeJoin` 走 `root_binary` 的计划表示路径。
6. 计划定型后调用 `ResolveIndices`：
   - 先解析 `PhysicalSchemaProducer` 自身；若失败立即返回。
   - 要求至少两个孩子，分别取得左右 schema；不足时返回 `merge join requires exactly two children`。错误文案写“exactly”，当前检查实际只拒绝少于两个，额外孩子不会在此处被拒绝。
   - 左键和左条件只对左 schema 解析，右键和右条件只对右 schema 解析。
   - 合并左右 schema 后解析 `OtherConditions`；合并失败返回 `merge join schemas are unavailable`。
   - 克隆输出 schema。对 `LeftOuterSemiJoin`/`AntiLeftOuterSemiJoin` 跳过末尾的匹配标志列，其余输出列通过单调前进方式映射到合并 schema，从而正确处理重复列引用。
   - 若未找到全部应解析输出列，返回包含计划 explain id 的错误；成功则用独立的输出 schema 替换旧 schema。
7. EXPLAIN 阶段按固定顺序追加连接类型、非内连接左侧、左右键、左右条件和其他条件；条件列表通过排序后的 explain 辅助函数渲染，降低无关顺序差异。

辅助属性流程中，`find_max_prefix_len` 用于选择最完整的有序键前缀；`reorder_by_offsets` 保证优先键与剩余键均保持确定顺序；`move_equal_to_other_conditions` 防止未被归并键吸收的等值条件丢失；`is_sort_prop_compatible_with_join_keys` 只允许跳过已证明常量的前导键，不能跨越普通键满足后续排序项。

候选枚举要求两侧顺序覆盖全部等值连接键。空排序直接生成孩子属性，混合方向直接拒绝，其余候选共享本次枚举的常量列集合。匹配成功后仍将完整归并键及统一方向传给孩子，同时带上 CTE 状态和下推限制。

## 数据与状态

节点的持久状态主要位于 `BasePhysicalJoin`、`Desc` 和 `CompareFuncs`。条件表达式在 `GetMergeJoin` 中通过 `CloneExpr` 建立所有权隔离；连接键从提取结果克隆。`Clone` 继续通过基类专用克隆路径隔离计划上下文和表达式状态，同时 `CompareFuncs` 的 `Arc` 可安全共享不可变比较逻辑。

常量列缓存的生命周期为一次 `GetMergeJoinCandidates` 调用。空集合也会缓存，后续候选复用同一集合。

`CompareFuncs` 的长度由构造当时的左键数量决定。两个公开构造入口都要求每个左键有 `RetType` 且 `ranger::chunk::GetCompareFunc` 支持该类型，否则使用 `expect` 触发 panic。该不变量意味着后续若直接修改连接键，必须同步重建比较函数；本文件没有公开的 `initCompareFuncs` 修复入口。

`ResolveIndices` 是原地状态转换：键和条件会被替换为带孩子下标的表达式，输出 schema 的列也被克隆后写入 `Index`。单调扫描依赖输出列顺序是左右合并 schema 的有序子序列；它特意不使用一般解析算法，以免重复列都绑定到第一次出现的位置。

`reorder_by_offsets` 假设所有偏移合法且通常无重复；越界会 panic，重复偏移会在前缀中重复元素。`move_equal_to_other_conditions` 用 `HashSet<usize>` 去重已使用偏移，越界偏移只会成为无匹配集合成员，不会访问数组。`find_max_prefix_len` 对空候选返回 `0`。

## 依赖与调用关系

直接 crate 依赖由 `Cargo.toml` 声明：

- `base` 提供 `ContextRef`、`JoinType`、`Plan`、`PhysicalPlan` 和 `Task`，形成公共计划接口。
- `logicalop` 提供 `LogicalJoin`，是 `GetMergeJoin` 的逻辑输入。
- `expression` 提供列、表达式克隆/解析、schema 合并和 EXPLAIN 工具，是本文件最主要的数据操作依赖。
- `property` 提供统计信息、任务类型和排序项；`costusage` 提供两版代价接口类型。
- `ranger` 的 `chunk::GetCompareFunc` 根据字段类型选择比较器；`types` 用于构造默认 Datum。
- crate 内部的 `BasePhysicalJoin`、`PhysicalSchemaProducer`、`NewBasePhysicalPlan` 和 `JoinCompareFunc` 提供具体节点骨架。

已核实的上游引用包括：

- `base_physical_plan.rs` 的规范寻优调用 `GetMergeJoinCandidates`，既有单节点路径使用 `GetMergeJoin(...).Init(...)`。
- `pkg/planner/cascades/old/implementation_rules.rs` 在 Hash Join/Apply 构造时复用 `GetMergeJoin` 抽出的 `BasePhysicalJoin`，并在 Merge Join 实现规则中构造真正的 `PhysicalMergeJoin`；其中 `BinaryJoinCostPlan for PlanAdapter<PhysicalMergeJoin>` 调用 `GetCost`。
- `physical_merge_join_test.rs` 覆盖辅助函数和常量前缀排序，`find_best_task_test.rs` 记录两侧孩子的实际 FD 提取次数。`joins_agg_aster_unit_test.rs` 覆盖 `ShouldSkipHashJoin` 的四种布尔组合。

已核实的下游消费者还包括：

- `lib.rs` 的宏接线使该类型实现通用具体物理算子能力，并在缓存快照契约表中登记 Go/Rust 类型映射。
- `cache_snapshot.rs` 对该节点进行动态下转，捕获并恢复 `BasePhysicalJoin`、`Desc` 和 `CompareFuncs`。
- `pkg/planner/core/flat_plan.rs` 根据连接类型为 Merge Join 的两个孩子标注 build/probe 侧。
- `pkg/planner/core/task.rs` 和 `pkg/planner/core/plan_cost_ver1.rs` 在另一套 `PlanKind` 表示中分别负责二元 root task 挂接与专用代价计算。

RustCodeGraph 的 `node --file` 报告该文件被六个文件使用，并明确列出 `statement_ru_plan_walk.rs`、旧 cascades 规则、`flat_plan.rs`、`base_physical_plan.rs`、`cache_snapshot.rs` 等；精确符号的 `callers/callees` 命令未返回边，因此上述具体调用边以直接引用搜索和源文件上下文复核。

## 错误处理与边界

- `GetMergeJoin` 对不能下转为 `ScalarFunction` 或不能提取左右列的等值条件静默跳过；这与“把未用等值条件转入其他条件”的辅助函数不是自动衔接关系，上游必须保证条件不会因此丢失。
- 两个构造入口在键缺少返回类型或类型无比较器时通过 `expect` panic，而不是返回 `Result`。任何新增键类型支持都必须先确保 `GetCompareFunc` 覆盖。
- `Clone`、两版计划代价函数和 `ResolveIndices` 传播 `expression::Error`；前两类主要委托基类，`ResolveIndices` 还产生孩子不足、schema 不可用和输出列不可解析三类本地错误。
- `ResolveIndices` 使用 `children[0]`、`children[1]` 前先检查数量，但不验证恰好为二；调用者仍应维持二元算子不变量。
- `ExplainInfo` 对非内连接读取第一个孩子时使用 `first()`，缺少孩子不会 panic，只是不输出 `left side`；归一化版本输出孩子类型，普通版本输出 explain id。
- `reorder_by_offsets` 对越界偏移没有防御，调用前必须验证偏移来自对应 `values`；这是扩展候选属性逻辑时的显式前置条件。
- 排序兼容函数比较列身份和常量集合。`try_to_get_child_req_prop` 检查升降序一致性，并拒绝依赖外连接补 NULL 一侧的输出顺序。
- 利用孩子现有顺序的候选拒绝 Enum/Set 键、NULL-safe 等值和不兼容的字符串字符集或排序规则。hint 冲突告警和强制 Merge Join 属于单独的规划路径。

## 并发与资源生命周期

本文件没有线程、异步任务、锁、channel、事务或 I/O；所有构造和索引解析均同步发生在规划阶段。`PhysicalMergeJoin` 的可变方法要求 `&mut self`，没有内部可变性或本文件自建的并发协议。

主要资源生命周期是计划对象和表达式所有权：构造时克隆条件/键；`Clone` 创建绑定到 `new_ctx` 的新基类；缓存快照在 `cache_snapshot.rs` 中捕获并恢复比较器；`CompareFuncs` 通过 `Arc` 克隆共享比较实现。孩子计划由 `BasePhysicalPlan` 持有，`Attach2Task` 把节点交给通用任务树，生命周期规则由 `base::PhysicalPlan`/`Task` 管理。

`MemoryUsage` 只估算节点基类、比较器 Vec 容器及布尔字段；它没有单独追踪 `Arc` 指向的共享函数对象，也不表示执行时输入缓冲、排序或结果行内存。性能判断需把上游排序代价和执行器资源一并纳入。

## 与 Go 版本的对应关系

Rust 比较器槽位使用 `Arc` 封装的 `JoinCompareFunc`，Go 使用 `expression.CompareFunc`。

明确差异如下：

- Go `GetMergeJoin` 同时处理原生和强制候选。Rust 由 `GetMergeJoinCandidates` 处理利用孩子现有顺序的路径，单节点构造和既有强制路径使用独立入口。
- Go `ShouldSkipHashJoin` 自行读取逻辑计划 hint 和 session 变量；Rust 接受两个已计算布尔值，因此调用者承担取值职责。
- Go `BuildMergeJoinPlan` 在 `Init` 后返回指针且当时未初始化比较器；Rust 返回值对象并立即按左键初始化比较器。
- Go `GetCost`/`Attach2Task`/两版计划代价委托 `utilfuncp` 中的专用回调；Rust 本文件分别使用简化和基类路径，另有 `PlanKind` 级专用函数存在于 core 文件中。
- Go `initCompareFuncs` 同时根据成对的左右键和表达式上下文选择比较器；Rust 只依据左键 `RetType` 选择 chunk 比较器。左右键类型/排序规则兼容必须由上游维持。
- 对应 Go `4cf8049d13c107666e29dfe172994c2de98bcebd`，Rust 在 `try_to_get_child_req_prop` 通过方向检查后才请求常量列，并对同次枚举中的所有候选最多调用一次逻辑连接的 `ExtractFD`。

## 扩展指南

- 新增或改变逻辑连接到 Merge Join 的转换时，优先检查 `GetMergeJoin` 以及真实上游候选枚举点 `base_physical_plan.rs`、旧 cascades `implementation_rules.rs`。若涉及未使用等值条件，必须明确调用或等价实现 `move_equal_to_other_conditions`，防止谓词丢失。
- 新增连接键类型时，先保证 `ranger::chunk::GetCompareFunc` 可返回比较器；若比较语义依赖左右两种类型、collation 或表达式上下文，应评估当前“仅看左键类型”的实现是否足够，并补充错误返回而非 panic 的设计。
- 改变键顺序或排序属性时，应成组维护左右键、可能存在的 NULL-equality 元数据、`Desc` 和 `CompareFuncs`；`reorder_by_offsets` 的偏移必须验证合法且不重复。同步扩展 `physical_merge_join_test.rs` 的前缀、重排、条件迁移与常量键测试。
- 改动输出 schema 或 join 类型时，应重点复核 `ResolveIndices` 对重复列和 outer-semi 末尾匹配标志的处理。回归测试必须放在独立测试文件，覆盖孩子不足、左右/合并 schema 解析失败和输出列不存在；不要把测试内嵌进生产 `.rs`。
- 改动缓存可克隆字段时，同时更新 `cache_snapshot.rs` 的 `CachedMergeJoin::capture/restore` 和 `lib.rs` 的缓存快照契约/生成器配置，确保 `Desc`、比较器及新字段往返一致。
- 改动代价或 task 挂接时，先判定使用的是具体 `PhysicalMergeJoin` 方法还是 `PlanKind::MergeJoin` 路径，并同步检查 `plan_cost_ver1.rs`、`task.rs`、`utilfuncp` 接口及旧 cascades 的 `BinaryJoinCostPlan`，避免两套表示漂移。
- 追求 Go 对齐时，按功能逐项核实 Enum/Set、NULL-safe 等值、collation、hint 冲突、outer join 排序和强制 Merge Join；不应仅复制大段 Go 代码或把未接线 helper 当成已生效行为。
- 性能风险集中在不完整排序兼容判断导致额外排序或错误选择、比较器与键不一致、以及输出 schema 解析退化。当前辅助算法均为线性扫描；不要无依据改成集合化处理而破坏顺序语义。
