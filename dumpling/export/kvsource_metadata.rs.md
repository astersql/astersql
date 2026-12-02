# `dumpling/export/kvsource_metadata.rs`

## 文件定位

以外部服务公开的逻辑 KV 为输入的只读元数据快照。

## 核心职责

按 Go 的 m 前缀范围发现分片，按需缓存分片并使用 TiDB 的结构化 hash 编解码读取元数据。

## 主要符号

`MetadataSnapshot`、`Metadata`、`MetadataIterator`。支持 point get、batch get 和正反向有界迭代。

## 执行流程

先发现分片，再按键范围加载有关分片。读取整段服务帧后，校验分片范围、排序并检查重复键，然后交给 TiDB hash 读路径。

## 数据与状态

每个分片有独立 OnceLock，缓存完整键值序列或读取错误。库、表、放置策略和 AutoID 使用真实元数据类型。

## 依赖与调用关系

使用 `astersql_structure` 的 hash 操作、`astersql_meta` 键帮助函数、实际模型解码以及 `dumpservice_client.rs`。

## 错误处理与边界

无效区间不会返回记录。点查缺失返回 KV NotFound。截断、失败 trailer、越界、重复键和无效元数据传播给来源。

## 并发与资源生命周期

分片首次加载期间独占缓存初始化，扫描关闭后只保留解码字节。迭代器 Close 时释放副本。

## 与 Go 版本的对应关系

对应 `dumpling/internal/kvsource/metadata.go` 的快照和 allocator 读取。AutoID 只读取水位，将下一个值交给 schema 渲染。

## 扩展指南

维护元数据格式时先使用实际写入端编码构造夹具，再覆盖正常读取、排序和失败中止。
