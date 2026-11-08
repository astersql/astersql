# PostgreSQL 索引统计的兼容边界

AsterSQL 将索引条目存储在分布式 KV 中。PostgreSQL 的 `pg_class.relpages` 估计的是一条关系占用的 PostgreSQL 关系页。KV 字节数、Region 数或底层存储块数量有各自的统计含义，无法用来报告同一指标。

pgJDBC 42.7.8 的 `DatabaseMetaData.getIndexInfo` 直接选择 `pg_class.reltuples` 和 `pg_class.relpages`，并在 14 列结果中分别返回 `CARDINALITY` 和 `PAGES`。两种 `approximate` 参数值使用相同的统计来源。

- `CARDINALITY` 保留 `float4`（OID 700）。有适用的已发布 ANALYZE 索引统计时，使用其条目数估计，包括 NULL 键条目。没有有效估计时返回 SQL NULL。已分析的空索引可以报告真实的零。
- `PAGES` 保留 `int4`（OID 23），在缺少 PostgreSQL 关系页数据的 AsterSQL 存储上返回 SQL NULL。兼容验收覆盖类型、列位置和 JDBC 的 `wasNull()`，物理页数比较不适用。
- 两列的来源属性保留 `pg_class.reltuples`（11）和 `pg_class.relpages`（10）。目录查询和原版驱动都能在统计缺失时读取其余元数据。

`ASC_OR_DESC` 和 `FILTER_CONDITION` 仍遵循索引形态契约。默认升序的普通 B-tree 键返回 `A`，无谓词返回 SQL NULL。DESC 和部分索引在 AsterSQL 以 SQLSTATE `0A000` 在发布前拒绝。PostgreSQL 接受这两种形态并返回实际方向和谓词。
