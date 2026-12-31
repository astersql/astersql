# 任务 14：ABS 空值与零行描述（`pg20_coexist_abs_null`）

验证状态：已完成本地与 PG 18.4 / MySQL 8.0.46 四端参考差分、线级 NULL 载荷/空值位图与清理验收（保留 PG 18.6 精确版本缺口，绝不降级伪报）

## 测试入口与产物

- Rust 集成测试入口：`pkg/server/pg_client_integration_test.rs::pg20_coexist_abs_null`（Rust `task_id = "pg20_14_abs_null"`）
- 关联既有协议契约测试：`pkg/server/pg_query_test.rs::pg_function_01`（调用 `signed_abs_protocol_contract`）
- 公共 Rust 探针：`pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe`
- 共享双入口夹具与 ABS 共用描述比较辅助：`pkg/server/testdata/pg20_coexist_common.py`（复用任务 13 交接的 ABS 共用接口）
- Python 双入口验收脚本：`pkg/server/testdata/pg20_coexist_14_abs_null.py`
- 计划来源：`.plans/2026-12-30-postgresql18-双方言验收补证/plan.md` 与 `14-ABS空值与零行描述.md`
- 聚焦验证命令（领取 Cargo 共享槽位后执行）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_null -- --exact --nocapture --test-threads=1
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg_function_01 -- --exact --nocapture --test-threads=1
  ```

## 冻结输入

- 同 Server 双入口实例：同一 `Server` 同时暴露 PostgreSQL 与 MySQL 临时 TCP listener，共享 `Domain`（存储模式：`CreateAnalyzeSession` 测试存储，不冒充 RealTiKV）；运行期采集 `server_pid`、`pg_port`、`mysql_port`、`pg_backend_pid`、`mysql_connection_id`、`git_sha`、`git_dirty`、编码、时区、`search_path`、`sql_mode`、协议与实际隔离级别。
- 同语句重绑序列与零行绑定序列：
  - 同语句重绑：`REBIND_SEQUENCE = (None, -42, None)`（依次验证 `NULL -> 42 -> NULL`，防止 NULL 变空串、空值行被丢弃或第三次重绑残留旧值 `42`）。
  - 零行绑定：`ZERO_BIND_SEQUENCE = (None, -42, -1)`（`WHERE 1=0` 均返回 0 行且列描述与非零行完全一致）。
- PG SQL 变体（双写法 × 双类型 × 值/零行）：
  - 未限定写法：`SELECT abs(NULL::int4|int8) AS v`、`SELECT abs((-42)::int4|int8) AS v`、`SELECT abs($1::int4|int8) AS v` 及各自 `WHERE 1=0` 变体；
  - 显式 `pg_catalog` + ISO `CAST` 对照：`SELECT pg_catalog.abs(CAST(NULL AS integer|bigint)) AS v`、`SELECT pg_catalog.abs(CAST((-42) AS integer|bigint)) AS v`、`SELECT pg_catalog.abs(CAST($1 AS integer|bigint)) AS v` 及各自 `WHERE 1=0` 变体；
  - 覆盖路径：Simple、`PQexecParams`、`PQprepare`/`PQdescribePrepared`/`PQexecPrepared`（text `format=0` 与 binary `format=1`，大端 `!i`/`!q`）、RawPgWire（`3.0` / `3.2`）；
  - 协议模式：`h.protocol_modes()`（libpq 18.0 `default` / `3.0` / `3.2`）。
- MySQL SQL 变体：
  - 普通路径 `COM_QUERY`：`SELECT ABS(CAST(NULL AS SIGNED)) AS v`、`SELECT ABS(CAST(-42 AS SIGNED)) AS v`、`SELECT ABS(CAST(NULL|-42|-1 AS SIGNED)) AS v WHERE 1=0`；
  - 准备路径 `COM_STMT_PREPARE` / `COM_STMT_EXECUTE`：`SELECT ABS(CAST(? AS SIGNED)) AS v`（绑定 `MYSQL_TYPE_LONGLONG = 8`，同语句按 `None -> -42 -> None` 重绑）与 `SELECT ABS(CAST(? AS SIGNED)) AS v WHERE 1=0`（绑定 `None / -42 / -1`）；
  - 线级探测：独立 MySQL 连接采集 `COM_QUERY` 与 `COM_STMT_EXECUTE` 原始行包字节并与 MySQL 8.0.46 参考端逐字节比对。
- 交错顺序与错误恢复：
  - `P → M → P`（`abs_null_zero_P_M_P_{default,3.0,3.2}`）与反序 `M → P → M`（`abs_null_zero_M_P_M_{default,3.0,3.2}`）；
  - 错误描述与跨入口即时恢复（`abs_null_zero_error_recovery_{default,3.0,3.2}`）：PG `SELECT abs() AS v`（`42883`）、`SELECT abs(NULL::text) AS v`（`42883`）与 MySQL `SELECT ABS() AS v`（`1582 / 42000`），确认无伪列描述/数据行并在原连接与另一入口立即恢复合法 `NULL` / `-42` / `WHERE 1=0` 查询。
- 副作用哨兵：初末核验 `public.t`、`{db_d}.t` = `[(1, 10)]`、哨兵 `{db_e}.t` = `[(1, 90)]`、`information_schema.tables` 目录映射以及 PG `search_path`/`current_user`、MySQL `@@sql_mode` 快照，并在收尾新建独立 PG 与 MySQL 连接复核。

## 逐方言实测断言与四端差分结论

### PostgreSQL 侧（Local AsterSQL vs PG 18.4 `server_version_num = 180004`）

- `int4` / `integer`（未限定与 `pg_catalog.abs(CAST(... AS integer))`）：
  - 普通查询、准备描述（`PQdescribePrepared` / `Describe('S')`）、`PQexecParams`、`PQexecPrepared` 与 `WHERE 1=0` 零行查询的 7 项字段全部与 PG 18.4 严格一致：`name="v"`, `oid=23`, `size=4`, `mod=-1`, `format=0|1`, `table=0`, `attribute=0`（`exact_field_match = true`, `metadata_deltas = {}`）。
  - `ParameterDescription = [23]`。
- `int8` / `bigint`（未限定与 `pg_catalog.abs(CAST(... AS bigint))`）：
  - 普通查询、准备描述、扩展执行、同语句重绑与 `WHERE 1=0` 零行查询的 7 项字段全部与 PG 18.4 严格一致：`name="v"`, `oid=20`, `size=8`, `mod=-1`, `format=0|1`, `table=0`, `attribute=0`（`exact_field_match = true`, `metadata_deltas = {}`）。
  - `ParameterDescription = [20]`。
- RawPgWire（`3.0` 与 `3.2`）线级 `DataRow` 实测载荷：
  - 同语句 `NULL -> -42 -> NULL` 重绑（text）：`["0001ffffffff", "0001000000023432", "0001ffffffff"]`，`NULL` 严格为 1 列长度 `-1`（区别于空串 `000100000000`），且第三次重绑不残留旧值 `42`；
  - 同语句 `NULL -> -42 -> NULL` 重绑（binary int4）：`["0001ffffffff", "0001000000040000002a", "0001ffffffff"]`（int8 为 `000100000008000000000000002a`）；
  - `WHERE 1=0`（绑定 `NULL` 与 `-42`，text/binary）：携带完整 `RowDescription`，严格 `0` 个 `DataRow` 帧，`CommandComplete = SELECT 0`；
  - 错误路径 `SELECT abs() AS v` 仅 `[E, Z('I')]`（`42883`），紧接着 `SELECT abs(NULL::int4) AS v` 立即恢复 `[T, D, C, Z]` 且 `D = 0001ffffffff`。

### MySQL 侧（Local AsterSQL vs MySQL 8.0.46）

- 普通 `COM_QUERY` 与准备 `COM_STMT_PREPARE`/`COM_STMT_EXECUTE` 返回值严格符合预期：
  - `NULL` 返回 1 行 `[[None]]`（不等于 `[[""]]` 也不等于 `[]`）；
  - 同语句重绑 `None -> -42 -> None` 依次返回 `[[None]]`、`[["42"]]`、`[[None]]`（无旧值残留）；
  - `WHERE 1=0`（常量与绑定 `None / -42 / -1`）均返回 0 行 `[]` 且保留完整 1 列 `ColumnDefinition41`；
  - `SELECT ABS() AS v` 返回 `1582 / 42000` 且无列定义/数据行并立即恢复。
- MySQL 线级空值字节与二进制空值位图实测（Local AsterSQL 与 MySQL 8.0.46 逐字节一致）：
  - `COM_QUERY` `NULL`：`0xfb`（`text_null_hex = "fb"`，区别于空串 `0x00`）；`-42`：`0x02 0x34 0x32`（`text_42_hex = "023432"`）；`WHERE 1=0`：0 个行包；
  - `COM_STMT_EXECUTE` 同语句 `NULL -> -42 -> NULL`：`bin_null_1_hex = "0004"`（header `0x00` + null bitmap `0x04`，即 col 0 对应 bit `0+2` 置位、无数据负载）→ `bin_42_hex = "00002a00000000000000"`（null bitmap `0x00` + 8 字节小端 `42`）→ `bin_null_2_hex = "0004"`；`WHERE 1=0`（绑定 `NULL` 与 `-42`）：0 个行包。
- `ColumnDefinition41` 核心语义、来源与标志位与 MySQL 8.0.46 完全一致：
  - `catalog="def"`, `schema=""`, `table=""`, `org_table=""`, `name="v"`, `org_name=""`, `type_code=8`（`MYSQL_TYPE_LONGLONG`）, `(flags & MYSQL_UNSIGNED_FLAG) == 0`（有符号）, `(flags & MYSQL_BINARY_FLAG) != 0`（`0x80`）, `charset=63`, `decimals=0`。
  - `flags` 在 `ABS(CAST(NULL AS SIGNED))`、`ABS(CAST(NULL AS SIGNED)) WHERE 1=0` 以及全部 `COM_STMT_PREPARE`/`COM_STMT_EXECUTE`（`NULL -> -42 -> NULL` 与 `WHERE 1=0`）上两端均为 `128`（`BINARY`）；普通非空 `ABS(CAST(-42 AS SIGNED))` 两端均为 `129`（`NOT_NULL|BINARY`）。
- 如实记录的 AsterSQL/TiDB 与 MySQL 8.0.46 实测差异（绝不伪报相等）：
  1. 显示长度 `length`：`22`（AsterSQL/TiDB）vs `21`（MySQL 8.0.46），已在 `events.jsonl` 的 `metadata_deltas` 透明记录。
  2. `COM_STMT_EXECUTE` 告警计数：普通 `COM_QUERY` 全部为 `warnings = 0`、`SHOW WARNINGS = []`；准备语句 `COM_STMT_EXECUTE` 遵循 Go TiDB `PhysicalTableDual` 计划缓存策略，输出 1 条 `Warning 1105: skip prepared plan-cache: get a TableDual plan`（`local_warnings = 1` vs `ref_warnings = 0`），经 `SHOW WARNINGS` 逐行核对确认零数据/类型/溢出告警，并在 `events.jsonl` 的 `warnings_delta` 中显式记录。

## 运行期实测证据（2026-12-30）

### 验证执行记录

- 代码基线：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）
- `PG_LIBPQ_LIBRARY`：`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq_version = 180000`）
- 参考环境：本机隔离临时目录 `/tmp/pg20_ref_t14.*` 启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46（测试后经 `trap` 停服并删除临时目录，无 DSN/口令落盘）
- 实际命令、槽位与结果：
  1. 改动前基线观测（无参考，槽位 `slot-1`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`）：
     `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_null -- --exact --nocapture --test-threads=1`
     - 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（耗时 `1.10s`，暴露旧脚本 `assertions = 0`、`ref_replayed_unique = 0`、probe/cleanup 混入 business）
  2. 补齐断言与四端差分后首次运行（PG 18.4 + MySQL 8.0.46，槽位 `slot-1`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`）：
     `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_null -- --exact --nocapture --test-threads=1`
     - 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（测试耗时 `1.76s`）
  3. 关联协议契约测试（槽位 `slot-2`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-2`）：
     `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg_function_01 -- --exact --nocapture --test-threads=1`
     - 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（耗时 `0.63s`）
  4. 同输入重复复验运行（PG 18.4 + MySQL 8.0.46，槽位 `slot-2`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-2`）：
     `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_null -- --exact --nocapture --test-threads=1`
     - 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（测试耗时 `1.34s`）

### 有效计数、清理与缺口汇总（交大计划 21 消费）

| 指标 | 首次完整运行 | 同输入重复复验 | 说明 |
| --- | --- | --- | --- |
| `passed` / `unique` / `raw_case_records` | `14` / `14` / `14` | `14` / `14` / `14` | `duplicate_case_ids = []`（9 业务 + 4 探测 + 1 清理） |
| 有效唯一业务场景数（`business_unique`） | `9` | `9` | `{P_M_P, M_P_M, error_recovery} × {default, 3.0, 3.2}` |
| 本地通过唯一业务数（`local_passed_unique`） | `9` | `9` | 全部 9 项本地双入口断言通过 |
| 已重放双端参考唯一业务数（`reference_replayed_unique`） | `9` | `9` | PG 18.4 + MySQL 8.0.46 真实双端协议重放全部通过 |
| 非目标 PG 版本参考且清理通过数（`non_target_pg_diff_and_cleanup_unique`） | `9` | `9` | PG `180004` + MySQL `8.0.46` + 独立清理验证 |
| 完整精确参考（PG 18.6 + MySQL 8）且清理通过数（`full_diff_and_cleanup_unique`） | `0` | `0` | 本机缺失 PG `180006` 精确参考实例，绝不降级伪报 |
| 阶段事件数（`stage_event_count`） | `12` | `12` | `events.jsonl` 共 26 行（12 stage + 14 case），脱敏检查通过 |
| 实测断言数（`assertion_count`） | `11434` | `11434` | 由 `CoexistHarness.check` 与 ABS 共用比较函数真实累计 |
| 失败 / 超时 / 跳过 / 清理错误 | `0` / `0` / `0` / `0` | `0` / `0` / `0` / `0` | `failed = false`，`cleanup_errors = []` |
| 停服前资源基线期限与实测 | `5000ms` / `0ms` | `5000ms` / `0ms` | `running_workers=0`, `open_contexts=0`, `active_executing_queries=0`, `copy_out_active_sessions=0`, `table/query_guards=0/0`, `resource_counts=[0,0,2]`（待 join 瞬态） |
| 停服后资源与双监听释放 | `[0, 0, 0]` / 双监听已关闭 | `[0, 0, 0]` / 双监听已关闭 | `pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 删除并查 `information_schema.schemata` 确认消失 |

### 缺口

1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：本机 Homebrew PostgreSQL 18 为 `18.4`（`180004`），已在 PG 18.4 与 MySQL 8.0.46 完成全部四端差分重放与线级空值字节校验；待提供 PostgreSQL `18.6`（`180006`）参考实例时用同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 9`。
2. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不替代 RealTiKV 持久化验证（范围外）。

### 脱敏原始证据索引

- 改动前基线观测（无参考）：`target/pg20-coexist-pg20_14_abs_null-93195_60904_1-1798648833510/`
- 首次完整双端参考运行：`target/pg20-coexist-pg20_14_abs_null-95238_61117_1-1798649071140/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 同输入重复复验运行：`target/pg20-coexist-pg20_14_abs_null-95991_61288_1-1798649136577/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，验证新证据目录、新库对象、0 清理错误与脱敏合规）
