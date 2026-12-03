# `pkg/expression/builtin.rs`

## 文件定位

提供正式动态表达式构造器：`BuildCastFunction`、`BuildGetVarFunction`、`BuildToBinaryFunction`、`BuildFromBinaryFunction`，负责类型标志、collation、常量折叠及会话变量读取边界。

## 核心职责

正式函数表注册单参数 `soundex`。工厂先按原参数推导排序规则，再完成字符串转换。返回宽度至少为四，未指定宽度沿用默认字段类型。标量 Datum 和向量列保存原始字节；签名不跨会话共享，也未分配下推编号。

1. 定义精简的字段类型、行列容器、求值上下文和表达式 trait，使基础构造、类型推导、逐行/批量求值及缓存语义能够独立验证（`types`、`chunk`、`EvalContext`、`Expression`）。
2. 为具体内置签名提供共享基类：保存参数、返回类型、 protobuf 签名码、collation、线程共享判定缓存和子表达式向量化判定（`baseBuiltinFunc`）。
3. 在构建期完成返回类型、字符集/排序规则、布尔标志、NULL 可达性和参数 CAST 推导（`newBaseBuiltinFunc*`、`newReturnFieldTypeForBaseBuiltinFunc`、`adjustNullFlagForReturnType`）。
4. 维护函数名、展示名和参数个数契约；正式层用完整 `BUILTIN_SPECS` 建立可并发读写的 `FunctionClassRegistry`，并保留独立扩展函数表 `extensionFuncs`。
5. 将函数类映射到具体工厂。`invoke_factory` 优先把 `grouping`/全文检索交给 planner bridge，其余从内建或运行时注册的工厂中构造签名，并用 `GeneratedPolicyBuiltin` 套用生成的线程安全策略。
6. 提供正式动态表达式构造器：`BuildCastFunction`、`BuildGetVarFunction`、`BuildToBinaryFunction`、`BuildFromBinaryFunction`，负责类型标志、collation、常量折叠及会话变量读取边界。
7. 提供基础过滤与按上下文缓存工具（`EvalBool`、`VecEvalBool`、`builtinFuncCache<T>`），并承载真值、`VALUES()`、比较/算术/JSON 等核心签名的正式实现和工厂选择。
8. 比较工厂在构造 `NullEQ` 时调用 `builtin_compare::refine_null_safe_duration_comparison`，使 TIME 列与非 TIME 参数的值相关精化不会被计划缓存复用。
9. `INTERVAL` 工厂按原始参数的求值类型和 NOT NULL 标记选择整数或实数签名，并把可空性存入 `CoreBuiltinKind::Interval`。克隆时复制整份签名状态，标量求值通过 `builtin_compare::eval_interval` 继续使用同一查找方式。

## 主要符号

- `EvalContext` / `SimpleEvalContext`：精简层只暴露稳定的 `CtxID()`；缓存以该 ID 区分语句/求值上下文。
- `Expression`：对象安全、可克隆且要求 `Send + Sync`。类型化 `Eval*` 默认返回“未实现”错误；`VecEval*` 默认逐行循环、遇错立即返回，并按 NULL 标志向结果列追加值或 NULL。
- `ScalarFunction` 与内部 `CastExpression`：前者保存精简函数名、参数和返回类型，后者只对整数、实数、字符串做实际互转，其他类型委托或报告不支持。它们属于前半的对照框架。
- `baseBuiltinFunc`：精简签名基类。`SetGeneratedSignature` 验证生成签名，`GeneratedSafeToShareAcrossSession`（由其调用链实现）使用原子状态缓存共享判定；`isChildrenVectorized` 用 `OnceLock<bool>` 缓存子节点判定；直接调用基类 `Eval*` 会产生“should never be called”错误。
- `newBaseBuiltinFunc`、`newBaseBuiltinFuncWithTp`、`newBaseBuiltinFuncWithFieldTypes`：依次覆盖已有返回字段类型、按 `EvalType` CAST、按显式 `FieldType` CAST 三种构造方式；缺少构建上下文或参数/类型数量不等时返回错误。
- `newReturnFieldTypeForBaseBuiltinFunc`：把 `EvalType` 映射到 MySQL 类型码、长度、小数位、binary charset/collation，并给比较、逻辑、`IN`、`LIKE` 等函数加布尔标志。
- `baseFunctionClass`：保存函数名和参数下界/上界；前半精简版本使用闭区间，正式版本以负的 `max_args` 表示无上限。
- `builtinFuncCache<T>`：单槽缓存 `(CtxID, value)`。读路径用 `RwLock`，初始化路径用 `Mutex` 做双重检查，只在构造成功后写入。
- `formal_registry::GeneratedBuiltinFactoryOutput` / `BuiltinFactory`：工厂结果必须携带已知生成签名；工厂签名接收正式 `BuildContext`、参数和 `FunctionClassMetadata`。
- `formal_registry::RegistryBuiltinBase`：正式签名共享状态，包含参数、返回类型、PB code、collator/collation 信息和 `RuntimeThreadSafetyPolicy`。`Recursive` 递归检查参数，`Never` 明确禁止跨会话共享。
- `formal_registry::functionClass`：正式函数类接口，负责 `getFunction`、按数量校验、展示名和可选元数据。`registeredFunctionClass`、`valuesFunctionClass`、`isTrueOrFalseFunctionClass` 分别覆盖普通注册函数、`VALUES()` 和真值判断。
- `formal_registry::FunctionClassRegistry`、`funcs`、`extensionFuncs`：以 `RwLock<HashMap<_, Arc<dyn functionClass>>>` 提供 `LoadOrStore`、`Store`、`Delete`、排序名称列表等并发注册能力；`funcs` 从静态规格初始化，`extensionFuncs` 初始为空。
- `formal_registry::registerBuiltinFactory` / `removeBuiltinFactory`：管理运行时工厂覆盖表；重复注册返回错误，删除在锁中毒时静默不操作。
- `formal_registry::BuildCastFunction` 等动态构造器：创建正式 `ScalarFunction`，设置 PB code、线程安全策略与字符集信息，并在允许时调用 `FoldConstant`。

## 执行流程

普通内置函数的构建主链如下：

1. 上游通过 `formal_registry::funcs.get(name)` 或 `Load(name)` 获取 `Arc<dyn functionClass>`；`lib.rs` 把该表和 trait 直接再导出给 crate 其余模块。
2. `functionClass::getFunction` 先调用 `baseFunctionClass::verifyArgs`。固定参数函数检查精确范围，可变参数函数使用负上界表示只校验最小值。
3. `registeredFunctionClass` 调用 `invoke_factory`。内置静态工厂在 `FunctionClassRegistry::from_specs` 初始化时加入工厂表；运行时工厂可由 `registerBuiltinFactory` 补充。
4. `invoke_factory` 对 planner bridge 专属函数走 `planner_bridge_kernel::build_builtin`；其余名称若存在函数规格但没有连接完整工厂，会返回“registered but ... not linked”，不会制造一个成功但无行为的桩。
5. 工厂根据参数求值类型、函数名和 `FunctionClassMetadata` 选择具体 `CoreBuiltinKind`/专用签名。比较函数先处理 NULL-safe TIME 的当前参数精化；随后必要时用 `BuildCastFunction` 调整参数类型，设置返回 `FieldType` 和 PB code，再产出 `GeneratedBuiltinFactoryOutput`。
6. `GeneratedPolicyBuiltin` 包裹具体 `builtinFunc`：所有标量/向量化求值、collation、相等比较和内存统计继续委托给内部函数，但跨会话共享判定按生成签名的策略执行。
7. 上层正式 `ScalarFunction` 持有返回类型和 `builtinFunc`；执行时由对应 `evalInt`/`evalString`/`vecEval*` 等入口得到 `(值, is_null)` 或错误。

动态 CAST 的流程略有不同：`BuildCastFunction` 复制目标类型，继承源表达式的 NOT NULL 约束（源可空时删除目标 NOT NULL），修正 BIT 到字符串的长度、字符串到 JSON 的 `ParseToJSONFlag`，继承 coercibility/repertoire，设置连接或源字符集，再选择 PB code。JSON CAST 原样返回，其余 CAST 经过常量折叠。`BuildGetVarFunction` 对只读且常量命名的用户变量可在构建期求值，否则保留动态节点；to/from-binary 构造器仅处理字符串，非字符串直接克隆原表达式。

`REGEXP_LIKE`、`REGEXP_INSTR`、`REGEXP_REPLACE` 的正式工厂先以原表达式推导排序规则，再为文本参数加隐式字符串转换。两个数值正则把输入排序规则和 numeric/ASCII 结果元数据存入签名。`REGEXP_REPLACE` 把推导出的字符集和排序规则写入字符串字段类型，并能把嵌套正则的整数结果转换为待替换文本。新增的 `REGEXP_LIKE` 标量入口复用 `RegexpEngine`，按输入排序规则选择默认大小写规则，传播 NULL 与正则错误。

精简过滤流程中，`EvalBool` 逐个求值过滤器，错误立即返回；NULL 或零会短路为 false。`VecEvalBool` 先按输入行数初始化 selection/null 位图，再逐行逐过滤器更新；它当前忽略 `_vec_enabled`，实际仍调用逐行 `EvalInt`。

## 数据与状态

- `types::FieldType` 保存类型码、flag、显示长度、小数位、字符集、collation 和枚举元素；`EvalType()` 将 MySQL 类型码归并到 Int/Real/Decimal/String/Datetime/Timestamp/Duration/Json/VectorFloat32。
- `chunk::Value` 是精简列容器的值联合，`Column` 保存值向量，`Chunk` 保存列、行数和可选 selection；`Iterator4Chunk` 迭代时尊重 selection 下标。
- NULL 不作为普通值隐式编码：精简 `Eval*` 返回三元组中的独立布尔位，正式 `builtinFunc` 返回 `Result<(T, bool), Error>`；列式结果则显式追加 `Value::Null`。
- `baseBuiltinFunc` 的 `generatedSignature`、`pbCode`、返回类型和 collation 是签名级状态；clone 会复制逻辑状态，但重新创建 `OnceLock`，避免把子节点向量化缓存错误地共享到已克隆参数树。
- `builtinFuncCache<T>` 只有一个上下文槽。切换到新 `CtxID` 会覆盖旧值；它不是保留所有会话结果的 map。构造错误不会写入缓存。
- 正式 `FunctionClassRegistry` 的条目用 `Arc` 共享，表本身用 `RwLock` 保护；`names()` 返回排序副本，因此调用者不能借此修改注册表。
- `CURRENT_INSERT_VALUES_READER` 是 `LazyLock<RwLock<Option<fn>>>`，为 `VALUES()` 提供可替换读取钩子；未注册时求值会报告边界错误，而不是猜测当前插入行。
- `RegistryBuiltinBase` 和 `GeneratedPolicyBuiltin` 都用 `AtomicU32` 缓存跨会话共享判定。正式层还保存真实 collator 对象及 coercibility/repertoire 等 collation 状态。

## 依赖与调用关系

`formal_registry` 的 PB 签名选择为 `CoreBuiltinKind::UnaryMinus(ETInt)` 返回 `UnaryMinusInt`、`ETDecimal` 返回 `UnaryMinusDecimal`，其余类型返回 `UnaryMinusReal`。这是正式表达式到 PB 的类型化编码接线；TiFlash 能力判断还必须通过 `infer_pushdown.rs` 的白名单、类型、黑名单和参数检查。

- 装配入口：`pkg/expression/lib.rs` 装入 `builtin.rs`，再导出 `formal_registry::{funcs, extensionFuncs, functionClass, registerBuiltinFactory, BuildCastFunction, ...}`；这是正式应用链的直接证据。
- 同包下游：各 `builtin_*.rs`、`core_support.rs`、`distsql_builtin.rs` 和表达式测试使用这些基类或正式注册 API。RustCodeGraph 将 `pkg/expression/builtin.rs` 标记为被 54 个文件使用，并能定位 `newBaseBuiltinFunc`、`builtinFuncCache`、`EvalBool`、`registerBuiltinFactory`、`FunctionClassRegistry`、`BuildCastFunction` 等定义。
- 工厂下游：生成线程安全策略来自 `builtin_threadsafe_generated_kernel`；特殊 planner 内置函数通过 `planner_bridge_kernel`；JSON 路径解析使用 `types_dependency::json_path` 与 `json_binary`。
- 比较精化：`core_builtin_factory` 把参数交给 `builtin_compare_kernel::refine_null_safe_duration_comparison`；该 helper 负责识别双向 `TIME <=> 非 TIME 常量`、固化当前参数、必要时将非法转换改写为恒假，并通过 `BuildContext` 禁止复用值相关计划。
- 类型/上下文下游：正式注册层使用 crate 的 `BuildContext`、`EvalContext`、`Expression`、`builtinFunc`、collator 和可选求值属性集合。动态变量函数读取 `EvalContext::GetUserVarsReader()`。
- Go 对照：`pkg/expression/builtin.go` 给出 `baseBuiltinFunc`、构造器、`functionClass`、`funcs`、展示名和缓存契约；`builtin.rs` 的 `formal_registry::BUILTIN_SPECS` 注释声明其参数规格逐项来自 Go `funcs` 表。
- Cargo 边界：`pkg/expression/Cargo.toml` 声明 expression crate 的内部 path 依赖及 parser/types/session variable 等依赖；本文件没有独立 feature gate，测试由 `lib.rs` 的显式模块和文件末尾 `#[cfg(test)]` 模块装入。

RustCodeGraph 对重名符号的调用边分辨有限：例如 `BuildCastFunction` 同时存在于 `builtin.rs` 和 `builtin_cast.rs`，其 `callers` 结果会合并候选。因此具体上游关系以 `lib.rs` 再导出和同包精确文本引用复核，不把空的 Rust callers 列表解释为“无人调用”。

## 错误处理与边界

- 精简层使用 `Error(String)`；正式层通过 crate 的 `errors::New`/`Error` 传播。构建上下文缺失、参数数量不一致、CAST 文本解析失败和未知类型都会返回显式错误。
- `Expression` 与 `baseBuiltinFunc` 的默认类型化求值是保护性失败路径。具体签名必须覆盖相应 `Eval*`/`eval*`；基类成功返回默认值不被允许。
- 函数规格存在但具体工厂未接线时，`invoke_factory` 返回错误。这一边界明确区分“函数名受支持”和“完整实现已链接”。
- `ValidateGeneratedBuiltinSignature` 与 `SetGeneratedSignature` 拒绝生成表中不存在的签名，避免未定义的线程安全策略进入运行时。
- 参数校验使用函数自己的 min/max 契约；正式 `VerifyArgsWrapper` 在名称未找到时按 Go 约定返回 `Ok(())`，因为其调用者应先保证函数受支持。这个行为与前半精简版本对未知函数报错不同，生产调用应使用正式再导出版本。
- `BuildGetVarFunction` 只有在变量名是非 deferred 常量且上下文声明其只读时才折叠；其他情况保留运行时读取，避免冻结可变会话状态。
- 锁中毒处理并不完全一致：关键工厂注册和 `LoadOrStore` 使用错误或 `expect` 暴露问题；部分查询/删除返回空值或跳过。扩展代码应延续所在 API 的既有策略，不能假设所有锁失败都会变成 `Result`。
- 本文件前半的 `CastExpression` 只覆盖少数精简类型转换；完整 SQL CAST 语义位于正式 `BuildCastFunction` 及相关 builtin 文件。不能用精简包装器证明所有 MySQL CAST 行为。

## 并发与资源生命周期

所有公开表达式对象要求 `Send + Sync`。`builtinFuncCache` 的快速路径持读锁，未命中后持初始化互斥锁并再次检查，保证相同上下文的并发初始化只执行一次；构造闭包完成后才取得写锁写入。`pkg/expression/builtin_test.rs::test_builtin_func_cache_concurrency` 和 `builtin_32_aster_unit_test.rs::cache_is_once_per_context_and_does_not_cache_errors` 都用 8 个线程验证该不变量，并验证失败不缓存。

正式注册表和工厂表以 `LazyLock` 延迟初始化、`RwLock` 保护读写。函数类通过 `Arc` 跨调用者共享；注册、删除或扩展函数表变更的生命周期是进程级，而不是单次查询级。`LoadOrStore` 在一个写锁临界区内完成检查和插入，返回值的布尔语义与 Go `sync.Map.LoadOrStore` 相同。

线程安全不是由“实现了 `Send + Sync`”单独决定。`RegistryBuiltinBase` 的 `RuntimeThreadSafetyPolicy::Recursive` 会递归检查参数，`Never` 永远拒绝跨会话共享；生成签名再由 `GeneratedPolicyBuiltin` 调用生成策略核验并缓存结果。用户变量和 `VALUES()` 这类依赖上下文的节点必须选用禁止共享或显式上下文读取的路径。

表达式 clone 会复制参数树和类型状态；原子缓存值按当前值重建，`OnceLock` 则重置。列式求值由调用者拥有输入 `Chunk` 和可变输出 `Column`，函数先清空输出再写入，错误时可能已经写入部分行，因此调用者只能在 `Ok(())` 后消费完整结果。

## 与 Go 版本的对应关系

单参数 `FROM_UNIXTIME` 由正式函数注册表构建为 DATETIME 表达式。执行时从当前上下文读取参数，以十进制拆分整秒和分数，按 FSP 在 UTC 上舍入后转换为会话墙钟时间。NULL、负值和超过 MySQL 可表示范围的秒数返回 NULL。该入口供语句摘要历史时间谓词使用，见 `builtin_time.go::evalFromUnixTime`。

Go 来源 `7fa5afdeb8412ec26fd848054a9bc1f703a2eb90` 的压缩向量通过最小局部接线进入现有 factory：`compress`/`uncompress` 使用二进制返回类型，`CoreBuiltinKind::Compression` 在 `evalBinaryDatum` 返回保留原字节的 Datum，NULL 直接传播，损坏流追加标准 ZlibData/ZlibBuffer 告警；向量入口逐行写入字节列。HEX/MD5 对二进制参数读取 Datum 的原字节，避免无效 UTF-8 经 String 转换损坏。其他签名与 PostgreSQL 方言可见性仍由既有注册规则处理。

NOW 在通用 FixedTimeZone 存在时以真实当前时钟加固定偏移构造本地日期，保留声明 FSP 的截断；未设置时保持命名时区路径。

Go 提交 `239252b4e9771f9661c82dc3912bd8f82d2c72b2` 在 `allowCmpArgsRefining4PlanCache` 中新增 NullEQ Duration 分支。Rust 正式工厂在类型选择和 CAST 之前调用同等 helper：含参数标记且启用缓存时设置 `NULL-safe duration comparison requires value-dependent refinement`，然后用本次参数值继续精化；普通 `TIME = ?` 不进入该分支，仍可缓存。

- Rust `baseBuiltinFunc` 对应 Go `builtin.go` 的同名结构：参数、返回类型、PB code、collator、子节点向量化、clone、相等比较、内存估算和基础 `eval*` 保护路径均保留相同职责。
- `newBaseBuiltinFunc*` 对应 Go 第 127、186、247、305 行附近的构造器；共同顺序是推导 collation、为参数构造 CAST、建立返回类型、再调整 NULL 标志。Rust 精简实现只实现了足够验证框架的转换子集，正式实现通过 crate 类型补足生产接线。
- 正式 `functionClass`、`baseFunctionClass`、`funcs` 和 `extensionFuncs` 对应 Go 的函数类接口、静态 `funcs` map 与扩展函数边界。Rust 用 `RwLock<HashMap>`/`Arc` 模拟 Go map 或并发映射的共享语义。
- `builtinFuncCache` 对应 Go 文件末尾的泛型缓存：按 statement context ID 命中、上下文变化后重建、并发仅构造一次、错误不缓存。Rust 测试实际执行这些断言，不只是保留 Go 注释。
- Go `builtin_test.go` 的 `TestIsNullFunc`、`TestLock` 在 Rust 对照测试中转调注册表 parity suite；其余大量 Go 注释用于保留迁移意图。真正的基础框架回归还在独立的 `builtin_32_aster_unit_test.rs`，符合测试与源文件分离要求。

## 扩展指南

新增普通内置函数时，应先确定它属于正式工厂链而不是前半精简框架：

1. 在 `formal_registry::BUILTIN_SPECS` 添加规范化名称与参数范围，并确保名称/别名和 Go `pkg/expression/builtin.go` 对齐。
2. 在适当的 `builtin_*.rs` 中实现独立 `builtinFunc`，不要把领域实现继续堆入公共基类；为签名设置准确返回 `FieldType`、PB code、collation 和 optional eval props。
3. 将名称接到静态工厂或用 `registerBuiltinFactory` 注册；工厂必须返回通过 `ValidateGeneratedBuiltinSignature` 的签名。若新增生成签名，同步更新线程安全生成表及其独立测试。
4. 明确线程策略：纯函数通常递归依赖子参数；读取会话变量、当前插入行或有副作用的函数应选 `Never` 或专用策略。不要仅为了通过 `Send + Sync` 而声明可跨会话共享。
5. 若参数需要隐式转换，复用正式 `BuildCastFunction`，并检查 NULL flag、BIT 长度、JSON parse flag、coercibility/repertoire 和常量折叠是否符合 Go。
6. 在独立测试文件中扩展：基础框架规则放 `pkg/expression/builtin_32_aster_unit_test.rs`，Go 顶层回归对应关系放 `pkg/expression/builtin_test.rs`，具体函数行为放相应 `builtin_*_test.rs`；不要把测试内嵌进 `builtin.rs`。
7. 至少覆盖正常值、NULL、错误、参数边界、标量/向量化一致性和跨上下文状态；涉及注册表时还要覆盖重复注册、删除恢复和并发访问。涉及 Go 对齐时保持原有分支与测试意图，不用缩减版实现代替完整行为。

修改已有函数时要特别检查两套同名 API。crate 外部通常通过 `lib.rs` 获得 `formal_registry` 的正式符号；仅修前半精简 `GetDisplayName`、`VerifyArgsWrapper` 或 `BuildCastFunction` 的同名概念，不一定会改变生产路径。

## PostgreSQL int4 显式转换（2026-10-24）

formal_registry::BuildCastFunction 使用已有 BuildContext::SQLDialect，在 PostgreSQL 且目标 TypeLong 时构造 PgInt4 动态签名。求值仅接受 NULL、整数或文本 Datum，复用 pg_cast_int4；不赋予 MySQL CAST protobuf 签名。MySQL 构造、警告和转换保持原路径。

### PostgreSQL限定布尔显式转换（任务3）

BuildCastFunction仅在PG方言及源/目标布尔身份存在时选择PgBoolean动态签名，正式表达式复用限定布尔内核，禁用MySQL转换与pushdown签名；MySQL继续原分派。

## PostgreSQL signed16（任务5）

正式BuildCastFunction在PG方言、TypeShort目标下复用严格整数DynamicBuiltin路径，调用pg_cast_int2并保持TypeShort返回身份；MySQL继续原有CAST/告警路径。

## PostgreSQL整数文本局部接线（任务6）

DynamicKind::PgInteger 的正式工厂目标从signed16/32扩至signed64；按目标宽度调用共享pg_cast_int2/4/8，避免PG int8文本走MySQL Datum转换。仅PostgreSQL方言选择此签名，NULL与其他方言原路径保持；builtin_cast_test::pg_integer_text_grammar覆盖三宽度真实工厂。

## PostgreSQL 有限 numeric 承载

PG无约束numeric CAST工厂用PgNumeric验证并返回精确载荷；禁用固定MyDecimal常量折叠。MySQL工厂原路径不变。固定容量EvalDecimal接口超容量显式拒绝，禁止取错值。

## PostgreSQL numeric声明

DynamicBuiltin::cast在求值前验证声明（包括NULL），规范PgNumeric解析后应用precision/scale，与session关系路径共用舍入和溢出策略。

### PG numeric 特殊值（任务10）

PG numeric CAST 的规范路径适用于无约束和有 typmod 的目标：复用 PgNumeric 解析、特殊值标签和 apply_modifier；NaN 可进入受限类型，无穷返回22003。正式 Eval 保留规范文本载荷，不经 MyDecimal 的有限值 API，MySQL 分支保持原状。

## 精确数值到整数转换（任务11）

PG numeric→signed CAST 使用 PgNumeric::to_signed，保持精确舍入和 22003；文本输入沿用严格整数解析。


## PostgreSQL float4 文本输入（任务16）

PostgreSQL 的 TypeFloat CAST 经 PgFloat4 分派调用共享 binary32 文本解析器；MySQL 分派和 pushdown 规则不变。

### 2026-10-26 浮点显式整数转换

PG float4/float8 转整数复用最近偶数舍入后检查目标有符号域；正式表达式和关系消费者共同覆盖，MySQL路径保持原逻辑。

浮点源收窄使用pg_narrow_float4直接二进制转换，避免精确中点经最短十进制中转改变舍入方向；有限溢出/非零下溢拒绝22003，NaN/无穷允许。

### 2026-10-26 浮点真实客户端差分（任务20）

PG目标TypeDouble在正式工厂选择PgFloat8分支，调用严格pg_cast_float8；MySQL保持既有Cast。

### 2026-10-26 varchar 字符长度（任务22）

共享 `pg_varchar` 按 Unicode 标量计数；显式 CAST 裁剪，赋值仅允许额外 U+0020，类型长度域为 1..10485760。沿已有 FieldType 文本身份及错误源传递，保留 MySQL 路径。回归见 `pg_extended_test::pg_scalar_22`、`builtin_cast_test::pg_scalar_22_formal_varchar` 和 `relational_value_test::pg_scalar_22_varchar_relational`。

### 2026-10-26 定长文本（任务23）

正式 PG CAST 按返回 FieldType 文本 OID 与源表达式类型调用 pg_text_cast；保留 PgBoolean 专属转换及 MySQL 分支。


## 2026-11-06 数据库授权事实与查询

has_database_privilege沿正式签名解析和core工厂注册2/3参数重载，结果为带IsBooleanFlag的bool。身份接受name/text/OID，末参仅text；严格NULL先于事实读取。执行期上下文提供共享数据库权限回调，禁止常量折叠及跨会话共享。

聚焦行为回归：`pg_catalog_test::cat14_17`。

## 命名空间授权（目录任务18）

has_schema_privilege复用数据库权限函数的2/3参typed签名、statement-owned ACL回调及bool工厂。身份仅允许name/text/OID，最后权限参数为text；严格NULL不读取事实。该共享signature复用已有线程安全方法，不新增伪函数结果。


## 表授权（目录任务19）

has_table_privilege复用现有PG权限函数的2/3参正式typed签名、bool工厂和statement-owned回调；identity为name/text/OID，权限为text，严格NULL不读取事实。

## 2026-11-06 列授权事实与查询（任务20）

注册has_column_privilege(3/4参数)与has_any_column_privilege(2/3参数)正式工厂；共享严格NULL、boolean/16返回和statement-owned evaluator。typed重载区分用户/name/OID、表/text/OID、列/name/int2；参数OID21作为属性号身份传递，禁止其他数值类型冒充。

## 类型授权（任务22）

任务22：正式注册has_type_privilege两/三参数工厂，沿既有对象权限函数的typed signature选择和严格NULL求值，不在表达式层伪造权限。

任务23：has_function_privilege 正式2/3参数工厂复用 has_* 的 typed text/name/OID 签名与 PgDatabasePrivilegeEvaluator，结果为bool；不在工厂内推断授权。

## 2026-11-07 目录任务26：真实函数签名可见性

FunctionClassRegistry在原扩展注册表内保存按运行时scope/真实对象OID索引的PG精确声明和同一functionClass；不把namespace/参数编码成函数别名。私有快照保留这些条目，原Go/MySQL名字表与参数边界不变。
