# `dumpling/export/kvsource_mysql_driver_type.rs`

## 文件定位

外部快照导出使用的 MySQL 结果列类型名映射。

## 核心职责

根据已归一化的协议类型、有无 unsigned 标志和是否为 binary charset，返回驱动对同一列报告的名称。

## 主要符号

`driver_database_type_name` 返回静态类型名。未知的协议类型对应空字符串。

## 执行流程

整型按驱动约定选择有符号或无符号拼写。字符和 blob 类型按 binary charset 选择名称。时态、二进制位串与扩展类型使用各自的类型名。

## 数据与状态

输入为三项协议元数据，映射本身无状态。

## 依赖与调用关系

`kvsource_rows.rs` 先按 TiDB 输出规则规范化类型，再调用本映射。协议常量来自 parser 的 MySQL 类型定义。

## 错误处理与边界

未知类型沿用 MySQL 驱动的空字符串，编码器按各文件格式的原有类型分支处理。

## 并发与资源生命周期

映射不分配共享状态和外部资源，可以在多个 writer 中同时使用。

## 与 Go 版本的对应关系

对应 `dumpling/internal/kvsource/mysql_driver_type.go` 的 MySQL 驱动类型映射及许可说明。

## 扩展指南

跟进 MySQL 驱动或 TiDB 协议元数据变化时，先验证协议类型归一化，再用同一数据对照 SQL 与外部服务导出。
