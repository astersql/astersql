# `pkg/server/pg_sql.rs`

PostgreSQL查询进入共享执行器之前的有界语法适配与源错误检查。使用token位置保留原输入定位，沿现有元数据/绑定接口处理DDL、类型、别名、RETURNING及关系重命名；不在适配层建立对象、授权或另一套执行状态。

## 数据库TEMPORARY权限消费者

CREATE TEMP TABLE规范化为共享执行器接受的TEMPORARY关键字，保留临时表类别；命名空间桥接沿pg_name，数据库TEMPORARY权限由共享临时身份分配器在产生局部对象前校验。语法适配器不授予权限。

聚焦回归：`pg_catalog_test::cat14_17`，涵盖真实非root连接、授权后建临时表、撤权后拒绝新表及已有表仍可读取。

## PostgreSQL 简单查询字面量

普通字符串进入原生解析器前转义反斜杠，保留 PostgreSQL 标准字符串的原值。GORM 经 pgx 简单协议发出的带引号 LIMIT 按 PostgreSQL bigint 输入处理，负数、溢出和非法文本保留对应 SQLSTATE。聚焦验证为 `pg_client_integration_test::cat14_62`。
