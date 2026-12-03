# `pkg/executor/aggfuncs/func_json_objectagg.rs`

## 文件定位

提供 SQL `JSON_OBJECTAGG(key, value)` 所需的一种 Rust 部分聚合状态 `JsonObjectAgg`，负责把已经完成类型转换的 `(可空字符串键, SpillValue)` 流收集成对象成员表。

## 核心职责

- `JsonObjectAgg::update` 顺序接收键值对、拒绝空键，并累计每次写入的内存增量。
- `JsonObjectAgg::merge` 把源状态的所有成员克隆进目标状态；冲突键由源状态覆盖目标状态，并按相同规则计量。
- `JsonObjectAgg::reset` 丢弃旧 map 并恢复为空状态；`result` 把空状态映射成 `None`，非空状态返回只读引用。
- `set` 同时写入成员并计算增量。`value_memory_delta` 按 Go `getValMemDelta` 的口径估算一个 `SpillValue` 的值内存。

职责边界很重要：调用者必须先把 SQL 值转换为 `SpillValue`，本文件也不验证二进制字符集键、参数个数或输出 JSON 的合法性。这些在 Go 版本中由 `jsonObjectAgg.UpdatePartialResult`、`getRealJSONValue` 和 `AppendFinalResult2Chunk` 承担。

## 主要符号

- `pub struct JsonObjectAgg`：唯一公开类型。内部私有字段 `entries: HashMap<String, SpillValue>` 保存对象成员；派生 `Clone`、`Debug`、`Default` 和 `PartialEq`，便于创建、复制和测试状态。
- `pub fn update(&mut self, v: impl IntoIterator<Item = (Option<String>, SpillValue)>) -> Result<i64, AggError>`：批量更新入口。返回本批写入的有符号内存净增量，遇到第一个 `None` 键即返回 `AggError`。
- `pub fn merge(&mut self, s: &Self) -> i64`：合并另一份部分聚合状态并返回目标状态的有符号内存净增量。
- `pub fn reset(&mut self)`：以新建 `HashMap` 替换旧表，而不是仅调用 `clear`，使旧表容量随旧值释放。
- `pub fn result(&self) -> Option<&HashMap<String, SpillValue>>`：空表返回 `None`，非空返回借用；不会复制或转移状态。
- `fn set(&mut self, key: String, value: SpillValue) -> i64`：写入键值。首次插入计入键和值，覆盖时扣除旧值大小。
- `fn value_memory_delta(value: &SpillValue) -> i64`：模块私有计量函数。固定加入 `DEF_INTERFACE_SIZE`，再依据 `SpillValue` 变体加入定长大小或载荷长度。

本文件没有 trait、模块级常量、条件编译项或异步函数。

## 执行流程

`update` 遍历输入，通过 `Option::ok_or_else` 将空键变成消息为 `JSON documents may not contain NULL member names` 的 `AggError`，其余键值交给 `set` 并累计增量。若一个批次前面已经写入若干成员、后面才遇到空键，函数直接报错，但不会回滚前面的写入，返回值也不携带此前已累计的增量。

`merge` 遍历源 `entries`，逐项克隆键和值后交给同一个 `set`。`destination.merge(&source)` 以源值覆盖目标中的同名键。不同键互不影响，源表迭代顺序不影响最终结果或增量。

`result` 只区分空与非空：空聚合返回 `None`，对应 Go 最终输出 NULL 的状态判断；它本身不创建 JSON。`reset` 后 `result` 再次为 `None`。

## 数据与状态

核心状态是 `HashMap<String, SpillValue>`。值覆盖 `SqlNull`、`Bool`、`Int64`、`Uint64`、`Float64`、`String`、`BinaryJson`、`Opaque`、`Time` 和 `Duration`。`SqlNull` 对应 Go 的 `nil`，占一个值槽且载荷为零，与带类型码和载荷的 `BinaryJson` 独立计量。Go 在进入 map 前还会把 `float32`、decimal 和字节切片转换成兼容 JSON 的表示。

内存增量是逻辑记账值。`set` 从 `HashMap::insert` 取得旧值，首次出现的键计入 UTF-8 字节长度及新值大小。覆盖时只返回新旧值大小的差额，缩小返回负数，同大小返回零。同一个键在批内反复覆盖时，中间差额相消。字符串使用 `len` 而非 `capacity`；`BinaryJson` 和 `Opaque` 在载荷长度外加一个类型码字节。此状态的统计范围为键和值，桶扩容不在当前 `HashMap` 口径内。

`result` 返回对内部 map 的共享借用，生命周期受 `&self` 约束；借用存在时 Rust 会阻止更新、合并或重置该状态。

## 依赖与调用关系

直接依赖均来自标准库或本 crate：`std::collections::HashMap` 提供状态容器；`crate::aggfuncs::SpillValue` 提供可落盘值类型；`AggError` 承载空键错误；`DEF_INTERFACE_SIZE`、`DEF_BOOL_SIZE`、`DEF_INT64_SIZE`、`DEF_UINT64_SIZE`、`DEF_FLOAT64_SIZE`、`DEF_TIME_SIZE` 和 `DEF_DURATION_SIZE` 定义 Go 对齐的计量常量。`Cargo.toml` 表明 crate 直接依赖 `astersql-types` 与 `astersql-util-serialization` 等组件，但本文件没有直接引用外部 crate。

上游静态关系为 `lib.rs` 声明公开模块；`func_json_objectagg_test.rs` 和 `go_scenario_coverage_test.rs` 导入并直接调用 `JsonObjectAgg`。`builder.rs::build_aggregate_function` 接受非 `Dedup` 的 JSON_OBJECTAGG 描述符并生成 `AggImplementation::JsonObjectAgg` 元数据，但当前图证据没有从该变体到本结构的实例化边。

相邻的 spill 路径操作的是 `aggfuncs.rs::JsonObjectPartialResult`，而非本文件的 `JsonObjectAgg`：`spill_serialize_helper.rs::serialize_json_object` 写出其键值对，`spill_deserialize_helper.rs::deserialize_json_object` 清空并重建该另一类型的 map。这两套相似状态目前不能在文档中视为同一对象。

## 错误处理与边界

唯一显式错误是空键：`update` 返回 `AggError`，错误消息与 MySQL/TiDB 的 NULL member name 约束对应。错误通过 `Result` 交给调用者处理，没有 panic 路径。由于更新不是事务性的，调用者若要求“整批成功或完全不变”，必须在外层预校验键或在临时状态上更新后再合并。

重复键不是错误；同一 `update` 批次中后出现的值覆盖先出现的值，`merge` 中源值覆盖目标值。空输入成功返回零且不改变状态。空状态通过 `result == None` 表示，而不是返回空 JSON 对象。

本文件不会拒绝二进制字符集键，也不会处理表达式求值错误、decimal 转换错误、无效 JSON 输出或不支持的第二参数类型。Go 文件中这些错误分别由 `UpdatePartialResult`、`getRealJSONValue` 和 `types.CreateBinaryJSONWithCheck` 等路径产生；为 Rust 补齐完整执行链时必须单独恢复这些约束。

## 并发与资源生命周期

类型没有内部锁、原子变量、任务或通道。所有修改方法都要求 `&mut self`，并发共享必须由上层分片状态或外部同步机制保证；文件本身不承诺多线程并发更新。`SpillValue` 和 `HashMap` 所有权随 `JsonObjectAgg` 生命周期管理，离开作用域时自动释放。

`update` 消费传入的键和值；`merge` 因只借用源状态而克隆每个键和值，源状态保持不变。`reset` 用新 map 替换旧 map，立即结束旧条目及旧容量的所有权。`result` 只暴露共享引用，避免调用者绕过更新方法修改 map。

## 与 Go 版本的对应关系

Rust `set` 对应 Go `partialResult4JsonObjectAgg.set` 的键、值和覆盖记账，分别由 `update` 和 `merge` 调用。Go 还通过 `MemAwareMap.Set` 累加桶扩容增量，并在 `getValMemDelta` 中列出 decimal 与 `[]uint8` 分支。Rust 调用者在进入状态前转换这些输入类型。

独立 Rust 回归用例覆盖 Go `TestMemJsonObjectaggReplacement` 中的字符串、二进制 JSON、opaque 和整数，逐行更新、部分结果合并、批量更新三种入口均检查重置前后的内存差额及最终二进制 JSON 对象。

## 扩展指南

若只增加 `SpillValue` 变体，必须同步修改 `value_memory_delta`，并检查 `spill_serialize_helper.rs` 与 `spill_deserialize_helper.rs` 的值协议；在独立的 `func_json_objectagg_test.rs` 增加新类型的 update、覆盖和 merge 计量测试。不要把测试内嵌到生产文件。

若要把本结构接入真实聚合执行链，应先确认 `AggImplementation::JsonObjectAgg` 的实例化位置，明确是复用 `JsonObjectAgg` 还是统一到 `JsonObjectPartialResult`，避免维护两套 map 状态。接线必须保留 Go 的参数求值、charset、类型转换、NULL key、输出 JSON、spill 和内存追踪语义，并用独立 Rust 测试覆盖；不能仅凭 builder 枚举存在就省略这些步骤。

若改变重复键策略或 merge 方向，要同时评估 hash/并行 partial 合并的确定性。SQL 语义要求保留“最后遇到的值”，而并行 merge 的实际顺序需要由上层执行器提供明确保证。若需要批量原子性，则应新增显式 API 或先在临时 map 中完成校验，不能悄悄改变现有 `update` 的部分写入行为。

每次写入只查询并更新一次 map，覆盖成功后释放旧值。合并仍需克隆源成员。优化时应保留覆盖差额的计算口径和测试预期。
