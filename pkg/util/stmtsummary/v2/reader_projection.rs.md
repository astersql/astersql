# `pkg/util/stmtsummary/v2/reader_projection.rs`

## 文件定位

本文件位于 v2 语句摘要历史读取器和完整 `StmtRecord` JSON 解码之间，负责把查询列转换为文本字段位图，并在 typed serde 解码前丢弃未请求的大型 SQL/计划字符串内容。

## 核心职责

- 根据 `INFORMATION_SCHEMA` 请求列选择 normalized SQL、binding SQL、sample SQL、previous SQL、sample plan、binary plan、plan hint 与 plan-cache 不适用原因。
- 保留请求字段的原始 JSON，未请求字段仅把合法字符串替换成空串，避免为其内容分配 `String`。
- 保持非文本字段、错误类型、重复键、未知字段、尾随内容和非法 JSON 的既有完整解码语义。
- 同时识别 Go 持久化格式的 snake-case 字段名与 Rust 历史日志已有的结构字段拼写。

## 主要符号

- `StmtRecordProjection { selected }` 是可复制的 1 字节选择位图。
- `makeStmtRecordProjection` 遍历请求列并设置对应位；全部八类文本都被请求时返回 `None`，让调用方保留完整解码快路。
- `StmtRecordProjection::project` 驱动顶层 JSON map 访问器，返回供 `StmtRecord` 解码的投影 JSON 字节。
- `ProjectionVisitor` 借用 `serde_json::value::RawValue`，对未选择的字符串写入 `""`，其它值逐字节保留。
- `projectedTextField` 把持久化键映射到选择位。

## 执行流程

`NewHistoryReader` 在后台线程启动前调用 `makeStmtRecordProjection`。窄列查询得到 `Some(StmtRecordProjection)`，位图随调度参数复制到每个 parse worker；请求所有文本列则得到 `None`。

parse worker 完成 digest 预过滤后调用 `project`。函数用 `String::from_utf8_lossy` 延续历史日志边界的非法 UTF-8 替换语义，再让 serde map visitor 按输入顺序读取键和借用的原始值。visitor 对每个字段重新写入 JSON 键：若字段属于八类文本、对应位未设置且值确实是 JSON 字符串，则写入空字符串；否则复制原值。完整对象结束后调用 `Deserializer::end` 拒绝尾随内容，结果再交给 `decodePersistedRecord`。

## 数据与状态

位 0–7 的顺序固定对应 normalized SQL、binding SQL、sample SQL、previous SQL、sample plan、sample binary plan、plan hint 和 plan-cache 不适用原因。`PLAN` 列同时选择 normalized SQL 与 sample plan，因为列工厂的失败诊断会输出查询文本。

投影本身无共享可变状态，也不缓存动态类型。Go 为反射结构缓存最多 256 个类型；Rust 的位图值就是完整状态，构造和复制均为常量空间。输出缓冲区初始最多预留 4 KiB，避免窄查询按被丢弃大文本的原始长度预分配；真正请求的大字段按需扩容。

## 依赖与调用关系

调用链是 `NewHistoryReader → makeStmtRecordProjection → scheduleTasks → parseWorker → StmtRecordProjection::project → decodePersistedRecord`。列名常量和 `model::ColumnInfo` 来自本 crate 的 [`column.rs`](column.rs) 与兼容层；JSON map、`RawValue` 和序列化错误来自启用 `raw_value` feature 的 `serde_json`。

## 错误处理与边界

顶层不是对象、JSON 截断、非法转义或存在尾随内容时，`project` 返回 `serde_json::Error`，parse worker 与既有完整解码路径一样跳过该损坏行。未请求字段的数字、布尔、数组、对象或 `null` 不会被空串掩盖，而是原样进入 `StmtRecord`，因此字段类型错误仍被拒绝。重复键保持输入顺序和重复次数，继续由 typed serde 决定接受或拒绝。

`String::from_utf8_lossy` 只在输入含非法 UTF-8 时分配替换后的文本；普通日志借用原字节。JSON 字符串内容由 `RawValue` 借用扫描，不构造未请求文本的 Rust `String`。

## 并发与资源生命周期

`StmtRecordProjection` 是 `Copy + Send` 的纯值，每个 worker 获得独立副本。`project` 的输出 `Vec<u8>` 和必要的 lossy 文本只存活到单条记录完整解码结束，不跨批次、线程或读取器生命周期保存。模块不持有文件、通道、锁或后台线程。

## 与 Go 版本的对应关系

来源提交 `427d737968296f4213153b54ab0774909f88e2a5` 的 `stmtRecordProjection` 用 `reflect.StructOf` 让未请求字段落入 `discardedString`，并缓存最多 256 个反射类型。本实现保留相同的八字段选择、全字段快路、`PLAN` 依赖、字符串/非字符串错误分界和完整记录过滤语义；Rust 以原始 JSON visitor 加 1 字节位图实现，不需要反射类型缓存。

独立测试 [`reader_projection_test.rs`](reader_projection_test.rs) 覆盖窄列丢弃、选择字段保留、`PLAN` 隐式依赖、全字段快路、JSON 接受性一致、非法 UTF-8、真实 HistoryReader 权限/digest/evicted/错误行路径，以及 Go benchmark 对应的有界工作负载。

## 扩展指南

- 新增会占用显著内存的持久化文本字段时，同步增加位、字段名映射、请求列映射和全字段常量，并扩充独立投影测试。
- 某个列工厂开始读取第二个文本字段时，必须在 `makeStmtRecordProjection` 中显式增加依赖；不要在列工厂内偷偷触发二次完整解码。
- 改变历史 JSON 字段名时同时保留必要旧拼写，避免轮转文件升级后不可读。
- 不要把权限、digest、时间或 evicted 过滤搬进本模块；它们属于 `reader.rs` 的完整记录语义。
