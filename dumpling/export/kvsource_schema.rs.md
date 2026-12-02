# `dumpling/export/kvsource_schema.rs`

## 文件定位

服务快照模式的库、表和放置策略 DDL 渲染。

## 核心职责

以服务元数据渲染 schema，使用快照的 AutoID 水位和与 SQL SHOW CREATE 共享的表渲染器。

## 主要符号

`create_database`、`create_table`、`create_policy`。

## 执行流程

按字符集目录确定库的默认校对规则。表先读取 allocator 值，再按 MySQL 默认引号、UTF8MB4 和 UTC 语义生成 DDL。

## 数据与状态

直接消费本次快照读出的元数据；生成的字符串按对象输出。

## 依赖与调用关系

库级字符集来自 parser charset，表定义使用 `ConcreteSession::render_show_create_table`，AutoID 通过 `kvsource_metadata.rs`。

## 错误处理与边界

读取或渲染失败带对应对象名称传播。SQL 引号与当前 Rust SHOW CREATE 一致。

## 并发与资源生命周期

渲染只读，并由准备阶段串行执行。没有数据库会话和 allocator 写入。

## 与 Go 版本的对应关系

对应 `kvsource/schema.go` 和 `context.go` 中读快照并使用固定设置渲染的入口。Rust 直接传必要参数给共享渲染器。

## 扩展指南

有新 DDL 属性时优先修改共享 renderer，并核对投影和 SQL 入口两条路径。
