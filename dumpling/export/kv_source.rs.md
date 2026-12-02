# `dumpling/export/kv_source.rs`

## 文件定位

Dumpling 的服务快照来源及任务生产器。

## 核心职责

发现公开库表，应用表和列过滤，准备可恢复的表定义，并把物理表分片转成 writer 任务。

## 主要符号

`KvSource::prepare`、`KvSource::produce`、`project_schemas`、`physical_table_ids`。

## 执行流程

从元数据快照构造库表列表，在写出前检查投影以及外键父表。生产时先发送策略、库和表元数据，再发现各物理表或分区的记录范围并派发分片任务。

## 数据与状态

`KvSource` 拥有客户端、按名称排序的库表和放置策略。表定义、投影列和客户端随任务共享。

## 依赖与调用关系

使用同目录的服务客户端、元数据读取器、schema 渲染与行迭代模块。输出接入 `Dumper` 与原生 `Writer`。

## 错误处理与边界

元数据读取和投影错误在派发前返回。分片发现失败或取消时返回错误，Dumper 停止任务并收回 writer。

## 并发与资源生命周期

写入线程共享客户端并独立消费分片。投影和发现由任务生产者执行。Dumper 等待线程结束后释放来源。

## 与 Go 版本的对应关系

对应 `dumpling/export/kv.go` 的来源准备与任务生产，以及 `kvsource/ranges.go` 中的物理表区间。

## 扩展指南

新增筛选规则时同时覆盖 schema-only、data-only、依赖投影和正常分片写出。
