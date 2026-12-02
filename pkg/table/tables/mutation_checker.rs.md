# `pkg/table/tables/mutation_checker.rs`

## 文件定位

校验已解码的单行变更和相关二级索引变更，对应同目录 Go 实现 `mutation_checker.go`。Rust 的公开检查入口接收预先整理的行、索引值与布局。

## 核心职责

- `check_data_consistency` 处理快退条件，先验证行和索引的 handle，再检查索引值。
- `check_handle_consistency` 验证索引 PUT 和行 PUT 的 handle 一致。
- `check_index_keys` 验证索引 PUT 对应新行，索引删除对应旧行。多值索引按需缓存源行数组的排序元素。
- `check_row_insertion_consistency` 可独立核对行变更中实际解码出的列。Go 和 Rust 的顶层入口均跳过这项额外检查。

## 主要符号

- `Mutation` 保存 key、value、索引 ID、可选整数 handle、已解码的索引值和行值。列值使用 `astersql_types::datum::Datum`，包括 SQL NULL、BinaryJSON、整数、浮点和字符串。
- `MutationFlags` 可以携带临时索引当前条目的 untouched 和删除状态。
- `IndexLayout` 将索引列映射到实际行偏移，携带数组列偏移以及多值索引标志。
- `compare_index_data_with_mv_cache` 使用布局选择标量比较或数组成员检查。
- `MvIndexSortedElems` 以源行列偏移为键，`compare_mv_index_value` 负责读取并惰性填充。
- `ConsistencyError` 区分行值、handle、索引值不一致、索引布局缺失以及 Datum 转换或比较失败。
- `compare_index_and_value` 公开提供标量比较或无缓存的数组成员检查。简化类型 `Datum` 仍供本 crate 的索引、分区和表模块使用。

## 执行流程

1. 分区表、流水线 DML、无有效 staging handle 直接成功。行 PUT 有 key 时先检查索引 PUT 的 handle。
2. 比较前屏蔽索引 ID 的临时标志并查询布局。存在布局的 untouched 临时索引跳过。空 value 或已标记删除的临时条目取旧行，其余取新行。对应源行缺失时跳过该条变更。
3. 按布局读取行列和索引列。数组列的源值为 JSON 时检查成员关系。真正的多值索引使用缓存，其他索引的数组列逐元素扫描。标量采用 SQL Datum 的二进制比较。
4. 空数组按 Go 原有约定通过。非空数组拒绝 SQL NULL 索引值。其余索引值转换为 BinaryJSON，然后用仓库现有的 `CompareBinaryJSON` 比较。
5. 缓存首次访问时复制并排序数组元素。二分查找匹配到元素即可返回。二分未命中时按原数组顺序重查，因为整数与浮点之间的 epsilon 等价关系不具传递性。

## 数据与状态

一次索引检查分别为新行和旧行维护缓存。同一行的多个索引或变更引用同一列时复用排序结果。普通索引、空数组和 SQL NULL 提前返回时不会分配新的缓存条目。排序和首次提取占用 O(N) 临时空间，排序用时 O(N log N)。缓存命中只进行 O(log N) 次元素比较，查找未命中时回退为 O(N) 扫描。源行和传入的变更不被修改。

## 依赖与调用关系

检查器复用仓库内的 `astersql-types` 和 `astersql-util-collate`，并使用 `index::INDEX_ID_MASK` 规范化索引 ID。调用链为 `check_data_consistency` → `check_index_keys` → `compare_index_data_with_mv_cache` → `compare_mv_index_value`。过滤测试从公开检查入口传入已解码变更，也直接验证无缓存分支。Rust 写入主链目前没有调用该检查器。

## 错误处理与边界

检查按首个错误返回。索引不一致错误携带索引 ID 和实际行偏移，索引布局缺失仍先于 untouched 快退。缺失的值继续按 SQL NULL 处理。SQL NULL 索引值与 JSON null 元素有不同含义，数组中的 JSON null 可以参与排序，SQL NULL 则在非空数组上直接产生不一致结果。

## 并发与资源生命周期

缓存只在一次检查期间存活，函数返回即释放。检查器借用行切片、变更和布局，不创建线程或锁。事务 staging 区和快照的生命周期由调用者管理。

## 与 Go 版本的对应关系

新旧行各自的缓存、数组列与多值索引标志的判定、转换顺序、空数组和 SQL NULL 分支、二分未命中后的逐元素复查，都对应 `ac53e23b5a29aeabfb672e2648b10fed6f7cc5dd`。Rust 的归并排序可以接受此比较器的非传递关系。Go 的 MemBuffer 读取、真实索引 KV 解码、前缀截断、会话排序规则、日志和表 DML 入口仍由 Go 侧现有路径提供。Rust 的预解码入口使用其自己的错误枚举和二进制排序规则。

## 扩展指南

构造布局时应将数组标志映射到实际源行偏移。调用者应在进入检查器前解析临时索引当前条目的状态。缓存只允许在同一次检查内对同一行复用。验证新增边界时应在同目录的 `mutation_checker_test.rs` 覆盖。
