# `dumpling/export/kvsource_rows.rs`

## 文件定位

将服务返回的表记录包装成标准 Dumpling 行迭代器。

## 核心职责

选择可导出的列，重建 SQL 客户端列类型名，并用真实 TiDB 行解码和 MySQL 文本协议 formatter 转换 KV。

## 主要符号

`visible_columns`、`column_type`、`KvTableData`、`KvRows`。

## 执行流程

按 writer 的上下文打开发给分片的 scan，预读第一行。每次解码都先恢复 row handle、列值和原始默认值，再填充 writer 的 RawBytes。

## 数据与状态

每个迭代器保存本分片的键值缓冲、列元数据、文本编码器和首个读取错误。SQL NULL 通过 None 表示。

## 依赖与调用关系

使用 `astersql_table` 的旧版和新版行解码、`astersql_tablecodec` 的句柄解析和 `astersql_format_textrow` 的 UTF8MB4 formatter。

## 错误处理与边界

元数据解析、记录缺损、预读失败和扫描终止异常均返回给 writer。

## 并发与资源生命周期

每个分片通过一条独立 HTTP/2 流读取，writer 线程各自持有 UTC 解码上下文。EOF、异常和 Close 均释放本流。

## 与 Go 版本的对应关系

对应 `kvsource/rows.go`、`column_type.go`、`mysql_driver_type.go`、`scanner.go` 中数据出口。

## 扩展指南

改动类型转换时用同样的 SQL 文本值与 KV 数据比对，覆盖 NULL、空字节、二进制和生成列。
