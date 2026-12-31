# 任务 13：ABS 普通值与双入口描述（`pg20_coexist_abs_values`）

验证状态：已完成本地与 PG 18.4 / MySQL 8.0.46 四端参考差分及清理验收（保留 PG 18.6 精确版本缺口，绝不降级伪报）

## 测试入口与产物

- Rust 集成测试入口：`pkg/server/pg_client_integration_test.rs::pg20_coexist_abs_values`（Rust `task_id = "pg20_13_abs_values"`）
- 关联既有协议契约测试：`pkg/server/pg_query_test.rs::pg_function_01`（调用 `signed_abs_protocol_contract`）
- 公共 Rust 探针：`pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe`
- 共享双入口夹具与 ABS 共用描述比较辅助：`pkg/server/testdata/pg20_coexist_common.py`（供任务 13–17 复用）
- Python 双入口验收脚本：`pkg/server/testdata/pg20_coexist_13_abs_values.py`
- 计划来源：`.plans/2026-12-30-postgresql18-双方言验收补证/plan.md` 与 `13-ABS普通值与双入口描述.md`
- 聚焦验证命令（领取 Cargo 共享槽位后执行）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_values -- --exact --nocapture --test-threads=1
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg_function_01 -- --exact --nocapture --test-threads=1
  ```

## 共用 ABS 字段与四端差分接口（交接任务 14–17）

在 `pkg/server/testdata/pg20_coexist_common.py` 末尾以纯增量方式新增（不改动既有签名）：
- 规范常量：`ABS_PG_INT4_SPEC`、`ABS_PG_INT8_SPEC`、`ABS_PG_TYPE_SPECS`、`ABS_PG_FIELD_KEYS`、`ABS_MYSQL_COL_KEYS`
- 编码与规范化：`abs_pg_spec`、`abs_pg_encode_param`、`abs_pg_expected_cell`、`abs_normalize_pg_field`、`abs_normalize_mysql_column`、`abs_is_tidb_plan_cache_skip_warning`
- 单端描述断言（经 `CoexistHarness.check` 计数）：`abs_assert_pg_field`、`abs_assert_mysql_column`、`abs_assert_pg_error_no_result`、`abs_assert_mysql_error_no_result`
- 四端差分比较：`abs_compare_pg_field_with_ref`、`abs_compare_mysql_column_with_ref`、`abs_compare_four_endpoints`

## 冻结输入

- 同 Server 双入口实例：同一 `Server` 同时暴露 PostgreSQL 与 MySQL 临时 TCP listener，共享 `Domain`（存储模式：`CreateAnalyzeSession` 测试存储，不冒充 RealTiKV）；运行期采集 `server_pid`、`pg_port`、`mysql_port`、`pg_backend_pid`、`mysql_connection_id`、`git_sha`、`git_dirty`、编码、时区、`search_path`、`sql_mode`、协议与实际隔离级别。
- 共享输入值集合与重绑序列：`VALUES = (-1, 0, 1)`，重绑循环 `REBIND_SEQUENCE = (-1, 0, 1, -1)`，期望绝对值集合 `("1", "0", "1", "1")`。
- PG SQL 变体（双写法 × 双类型）：
  - 未限定写法：`SELECT abs((<val>)::int4) AS v`、`SELECT abs((<val>)::int8) AS v`、`SELECT abs($1::int4) AS v`、`SELECT abs($1::int8) AS v`
  - 显式 `pg_catalog` + ISO `CAST` 对照：`SELECT pg_catalog.abs(CAST((<val>) AS integer)) AS v`、`SELECT pg_catalog.abs(CAST((<val>) AS bigint)) AS v`、`SELECT pg_catalog.abs(CAST($1 AS integer)) AS v`、`SELECT pg_catalog.abs(CAST($1 AS bigint)) AS v`
  - 覆盖路径：Simple、`PQexecParams`、`PQprepare`/`PQdescribePrepared`/`PQexecPrepared`（text `format=0` 与 binary `format=1`，大端 `!i`/`!q`）、RawPgWire（`3.0` / `3.2`）
  - 协议模式：`h.protocol_modes()`（libpq 18.0 `default` / `3.0` / `3.2`）
- MySQL SQL 变体：
  - 普通路径 `COM_QUERY`：`SELECT ABS(CAST(<val> AS SIGNED)) AS v`
  - 准备路径 `COM_STMT_PREPARE` / `COM_STMT_EXECUTE`：`SELECT ABS(CAST(? AS SIGNED)) AS v`（绑定 `MYSQL_TYPE_LONGLONG = 8`，完整重绑 `-1 -> 0 -> 1 -> -1`）
- 交错顺序与附加描述：
  - `P → M → P`（`abs_values_P_M_P_{default,3.0,3.2}`）与反序 `M → P → M`（`abs_values_M_P_M_{default,3.0,3.2}`）
  - NULL、零行（`WHERE 1=0`）与零参错误（PG `abs()` `42883` / MySQL `ABS()` `1582`/`42000`）描述保留与错误后即时恢复（`abs_values_null_zero_error_desc_{default,3.0,3.2}`）
- 副作用哨兵：初末核验 `public.t`、`{db_d}.t` = `[(1, 10)]`、哨兵 `{db_e}.t` = `[(1, 90)]`、`information_schema.tables` 目录映射以及 PG `search_path`/`current_user`、MySQL `@@sql_mode` 快照，并在收尾新建独立 PG 与 MySQL 连接复核。

## 逐方言实测断言与四端差分结论

### PostgreSQL 侧（Local AsterSQL vs PG 18.4 `server_version_num = 180004`）

- `int4` / `integer`（未限定与 `pg_catalog.abs(CAST(... AS integer))`）：
  - Text 值 `[["1"]]`, `[["0"]]`, `[["1"]]`；Binary 值 `struct.pack("!i", abs(val)).hex()`；
  - `ParameterDescription = [23]`；
  - `RowDescription` / libpq 7 项字段全部与 PG 18.4 严格一致：`name="v"`, `oid=23`, `size=4`, `mod=-1`, `format=0|1`, `table=0`, `attribute=0`（`exact_field_match = true`, `metadata_deltas = {}`）。
- `int8` / `bigint`（未限定与 `pg_catalog.abs(CAST(... AS bigint))`）：
  - Text 值 `[["1"]]`, `[["0"]]`, `[["1"]]`；Binary 值 `struct.pack("!q", abs(val)).hex()`；
  - `ParameterDescription = [20]`；
  - `RowDescription` / libpq 7 项字段全部与 PG 18.4 严格一致：`name="v"`, `oid=20`, `size=8`, `mod=-1`, `format=0|1`, `table=0`, `attribute=0`（`exact_field_match = true`, `metadata_deltas = {}`）。
- NULL 返回 1 行 `[[None]]`、`WHERE 1=0` 返回 0 行 `[]` 且完整保留 7 项字段描述；`SELECT abs() AS v` 返回 SQLSTATE `42883`、无 `RowDescription`/`DataRow`（RawPgWire 仅 `[E, Z('I')]`），后续合法 ABS 立即恢复。

### MySQL 侧（Local AsterSQL vs MySQL 8.0.46）

- 普通 `COM_QUERY` 与准备 `COM_STMT_PREPARE`/`COM_STMT_EXECUTE` 返回值均为 `[["1"]]`, `[["0"]]`, `[["1"]]`，NULL 返回 `[[None]]`，`WHERE 1=0` 返回 `[]`，`SELECT ABS() AS v` 返回 `1582 / 42000` 且无列定义/数据行并可立即恢复。
- `ColumnDefinition41` 核心语义与来源字段与 MySQL 8.0.46 完全一致：`catalog="def"`, `schema=""`, `table=""`, `org_table=""`, `name="v"`, `org_name=""`, `type_code=8`（`MYSQL_TYPE_LONGLONG`）, `(flags & MYSQL_UNSIGNED_FLAG) == 0`（有符号）, `(flags & MYSQL_BINARY_FLAG) != 0`（`0x80`）, `charset=63`, `decimals=0`。
- 如实记录的 AsterSQL/TiDB 与 MySQL 8.0.46 实测差异（绝不伪报相等）：
  1. `COM_QUERY`：`length` 为 `22`（AsterSQL/TiDB）vs `21`（MySQL 8.0.46）；`flags = 129`（`NOT_NULL|BINARY`）与 `warnings = 0`、`SHOW WARNINGS = []` 完全一致。
  2. `COM_STMT_PREPARE` / `COM_STMT_EXECUTE`：`length` 为 `22` vs `21`；`flags` 为 `129`（`NOT_NULL|BINARY`）vs `128`（`BINARY`，MySQL 8 对 `?` 参数列不置 `NOT_NULL_FLAG`）；且 AsterSQL 遵循 Go TiDB `pkg/planner/core/plan_cacheable_checker.go:616` 的 `PhysicalTableDual` 计划缓存策略，在执行无 `FROM` 参数化语句时输出 1 条 `Warning 1105: skip prepared plan-cache: get a TableDual plan`（`local_warnings = 1` vs `ref_warnings = 0`），经 `SHOW WARNINGS` 逐行校验确认零数据/类型/溢出告警，并在 `events.jsonl` 的 `warnings_delta` 与 `metadata_deltas` 中显式记录。

## 运行期实测证据（2026-12-30）

### 验证执行记录

- 代码基线：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）
- Cargo 共享槽位：`slot-1`
- 绝对路径 `CARGO_TARGET_DIR`：`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`
- `PG_LIBPQ_LIBRARY`：`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq_version = 180000`）
- 参考环境：本机隔离临时目录 `/tmp/pg20_ref_t13.*` 启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46（测试后经 `trap` 停服并删除临时目录，无 DSN/口令落盘）
- 实际命令与结果：
  1. `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg_function_01 -- --exact --nocapture --test-threads=1`
     - 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（耗时 `2.81s`，覆盖 `signed_abs_protocol_contract`）
  2. `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_values -- --exact --nocapture --test-threads=1`
     - 改动前基线观测（无参考）：退出码 `0`，`1 passed`，`assertions = 0`，`ref_replayed_unique = 0`
     - 补齐断言与四端差分后首次运行（PG 18.4 + MySQL 8.0.46）：退出码 `0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（耗时 `14.11s`）
     - 同输入重复复验运行（PG 18.4 + MySQL 8.0.46）：退出码 `0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（耗时 `9.50s`）

### 有效计数、清理与缺口汇总（交大计划 21 消费）

| 指标 | 首次运行 | 重复复验 | 说明 |
| --- | --- | --- | --- |
| `passed` / `unique` / `raw_case_records` | `13` / `13` / `13` | `13` / `13` / `13` | `duplicate_case_ids = []`（9 业务 + 3 探测 + 1 清理） |
| 有效唯一业务场景数（`business_unique`） | `9` | `9` | `{P_M_P, M_P_M, null_zero_error_desc} × {default, 3.0, 3.2}` |
| 本地通过唯一业务数（`local_passed_unique`） | `9` | `9` | 全部 9 项本地双入口断言通过 |
| 已重放双端参考唯一业务数（`reference_replayed_unique`） | `9` | `9` | PG 18.4 + MySQL 8.0.46 真实双端协议重放全部通过 |
| 非目标 PG 版本参考且清理通过数（`non_target_pg_diff_and_cleanup_unique`） | `9` | `9` | PG `180004` + MySQL `8.0.46` + 独立清理验证 |
| 完整精确参考（PG 18.6 + MySQL 8）且清理通过数（`full_diff_and_cleanup_unique`） | `0` | `0` | 本机缺失 PG `180006` 精确参考实例，绝不降级伪报 |
| 阶段事件数（`stage_event_count`） | `30` | `30` | `events.jsonl` 共 43 行（30 stage + 13 case） |
| 实测断言数（`assertion_count`） | `9457` | `9457` | 由 `CoexistHarness.check` 与 ABS 共用比较函数真实累计 |
| 失败 / 超时 / 跳过 / 清理错误 | `0` / `0` / `0` / `0` | `0` / `0` / `0` / `0` | `failed = false`，`cleanup_errors = []` |
| 停服前资源归零期限与实测 | `5000ms` / `0ms` | `5000ms` / `0ms` | `resource_counts = [0, 0, 0]`，`copy_out_active_sessions = 0`，`table/query_guards = 0/0` |
| 停服后资源与双监听释放 | `[0, 0, 0]` / 双监听已关闭 | `[0, 0, 0]` / 双监听已关闭 | `pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 删除并查 `information_schema.schemata` 确认消失 |

### 缺口

1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：本机 Homebrew PostgreSQL 18 为 `18.4`（`180004`），已在 PG 18.4 与 MySQL 8.0.46 完成全部四端差分重放；待提供 PostgreSQL `18.6`（`180006`）参考实例时用同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 9`。
2. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不替代 RealTiKV 持久化验证（范围外）。

### 脱敏原始证据索引

- 改动前基线观测（无参考）：`target/pg20-coexist-pg20_13_abs_values-79691_56348_1-1798645368943/`
- 首次完整双端参考运行：`target/pg20-coexist-pg20_13_abs_values-60774_56769_1-1798645941739/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 同输入重复复验运行：`target/pg20-coexist-pg20_13_abs_values-63256_56866_1-1798646002537/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，验证新证据目录、新库对象与 0 清理错误）
