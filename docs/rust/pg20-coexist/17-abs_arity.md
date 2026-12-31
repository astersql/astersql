# 任务 17：ABS 参数数目错误隔离（`pg20_coexist_abs_arity`）

验证状态：已完成本地与 PG 18.4 / MySQL 8.0.46 四端参考差分、协议阶段锁死、反假阳性对照、双入口交错恢复与独立清理验收（保留 PG 18.6 精确版本缺口，绝不降级伪报）

## 测试入口与产物

- Rust 集成测试入口：`pkg/server/pg_client_integration_test.rs::pg20_coexist_abs_arity`（Rust `task_id = "pg20_17_abs_arity"`）
- 关联既有协议契约测试：`pkg/server/pg_query_test.rs::pg_function_01`（调用 `signed_abs_protocol_contract`）与 `pkg/server/pg_query_test.rs::pg_function_01_mysql`
- 公共 Rust 探针：`pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe`
- 共享双入口夹具与 ABS 共用描述比较辅助：`pkg/server/testdata/pg20_coexist_common.py`（复用任务 13 交接的 ABS 共用接口）
- Python 双入口验收脚本：`pkg/server/testdata/pg20_coexist_17_abs_arity.py`
- 计划来源：`.plans/2026-12-30-postgresql18-双方言验收补证/plan.md` 与 `17-ABS参数数目错误隔离.md`
- 聚焦验证命令（领取 Cargo 共享槽位后执行）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_arity -- --exact --nocapture --test-threads=1
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg_function_01 -- --exact --nocapture --test-threads=1
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg_function_01_mysql -- --exact --nocapture --test-threads=1
  ```

## 冻结输入

- 同 Server 双入口实例：同一 `Server` 同时暴露 PostgreSQL 与 MySQL 临时 TCP listener，共享 `Domain`（存储模式：`CreateAnalyzeSession` 测试存储，不冒充 RealTiKV）；运行期采集 `server_pid`、`pg_port`、`mysql_port`、`pg_backend_pid`、`mysql_connection_id`、`git_sha`、`git_dirty`、编码、时区、`search_path`、`sql_mode`、协议与实际隔离级别。
- 合法对照与重绑输入（失败前、失败期间对端、失败后恢复统一使用）：
  - 单参对照常量：`CONTROL_VAL = -7` → 期望 `7`；
  - 预存合法准备语句重绑序列：`REBIND_SEQUENCE = (-7, None, -7)`（错误前预先 `PQprepare` / `COM_STMT_PREPARE` 合法单参语句，错误后在同一连接复用原语句重绑，证明准备语句与签名未被污染）；
  - 同步覆盖 `NULL`（`[[None]]`）与零行 `WHERE 1=0`（`[]` 且保留完整列定义）。
- PG 非法参数数目输入（覆盖未限定 `abs` 与 `pg_catalog.abs`、常量与参数化、Simple / `PQprepare` / `PQexecParams` / 显式 `BEGIN`/`ROLLBACK` / RawPgWire `3.0` & `3.2`）：
  - 零参：`SELECT abs() AS v`、`SELECT pg_catalog.abs() AS v`；
  - 双参常量：`SELECT abs(1::int4, 2::int4) AS v`、`SELECT pg_catalog.abs(CAST(1 AS integer), CAST(2 AS integer)) AS v`；
  - 双参参数化：`SELECT abs($1::int4, $2::int4) AS v`（OID `[23, 23]`，text & binary）、`SELECT pg_catalog.abs(CAST($1 AS bigint), CAST($2 AS bigint)) AS v`（OID `[20, 20]`，text & binary）；
  - 协议模式：`h.protocol_modes()`（libpq 18.0 `default` / `3.0` / `3.2`）及 `RawPgWire` `3.0` / `3.2`。
- MySQL 非法参数数目输入（覆盖 `COM_QUERY`、`COM_STMT_PREPARE`、显式 `BEGIN`/`ROLLBACK`）：
  - 零参：`SELECT ABS() AS v`；
  - 双参常量：`SELECT ABS(1, 2) AS v`；
  - 双参参数化：`SELECT ABS(?, ?) AS v`、`SELECT ABS(CAST(? AS SIGNED), CAST(? AS SIGNED)) AS v`。
- 双向交错顺序：`P → M → P`（`abs_arity_interleave_P_M_P_{default,3.0,3.2}`）与反序 `M → P → M`（`abs_arity_interleave_M_P_M_{default,3.0,3.2}`），每轮交替检查对端与原连接的常量、准备语句重绑、`NULL` 与 `WHERE 1=0`。
- 副作用哨兵：初末核验 `public.t`、`{db_d}.t` = `[(1, 10)]`、哨兵 `{db_e}.t` = `[(1, 90)]`、`information_schema.tables` 目录映射以及 PG `search_path`/`current_user`、MySQL `@@sql_mode` 快照，并在收尾新建独立 PG 与 MySQL 连接复核。

## 逐方言实测断言与四端差分结论

### PostgreSQL 侧（Local AsterSQL vs PG 18.4 `server_version_num = 180004`）

- 协议阶段与诊断（6 条非法参数数目 SQL 跨 Simple、`PQprepare`、`PQexecParams` 与 RawPgWire `3.0`/`3.2` 与 PG 18.4 **阶段、SQLSTATE、消息、零列/零行与事务态 100% 一致**）：
  - Simple 查询全部在 `simple_analyze` 阶段拒绝，Extended `PQprepare` 与 `PQexecParams` 全部严格锁定在 `extended_parse_analyze` 阶段拒绝（不允许延迟到 Execute）；
  - 全部返回 `PGRES_FATAL_ERROR`、SQLSTATE `42883`（明确排除语法错 `42601`、网络错误与缺工厂假阳性）、`field_count = 0`、`row_count = 0`，且错误消息与 PG 18.4 逐字节完全一致（`exact_message_match = true`）：
    - `function abs() does not exist`
    - `function pg_catalog.abs() does not exist`
    - `function abs(integer, integer) does not exist`
    - `function pg_catalog.abs(integer, integer) does not exist`
    - `function abs(bigint, bigint) does not exist`
    - `function pg_catalog.abs(bigint, bigint) does not exist`
  - 显式事务：`BEGIN`（`T`）→ `SELECT abs() AS v`（`tx_simple_analyze`, `42883`, `E`）→ 原连接发合法查询返回 `25P02` 且保持 `E`（期间对端 MySQL 正常返回 `7`、`NULL`、`WHERE 1=0`）→ `ROLLBACK`（回 `I`）→ 原连接合法 `int4`/`int8` 恢复。
- `RawPgWire` `3.0` 与 `3.2` 线级严格帧序：
  - Simple `Q` 与 Extended `Parse + Describe('S') + Sync` 全部严格返回 `["E", "Z"]`（自动提交 `Z('I')`，显式事务内 `Z('E')`），无任何 `1`/`2`/`t`/`T`/`D`/`C` 伪成功帧；
  - 同一 wire 连接立即恢复 `int4`（`23/4/-1`）与 `int8`（`20/8/-1`）的 `-7 -> 7`、`NULL -> [[None]]`、`WHERE 1=0 -> ["T", "C", "Z"]`（0 个 `DataRow` 帧）。
- 失败前后与恢复列定义（复用任务 13 ABS 共用比较函数）：
  - `int4`（`oid=23, size=4, mod=-1, table=0, attribute=0`）与 `int8`（`oid=20, size=8, mod=-1, table=0, attribute=0`）在 Simple、`PQexecParams`、`PQdescribePrepared`、`PQexecPrepared`（text/binary 重绑 `-7 -> NULL -> -7`）、`NULL` 与 `WHERE 1=0` 全部与 PG 18.4 `exact_field_match = true`（`metadata_deltas = {}`），失败前后零漂移。

### MySQL 侧（Local AsterSQL vs MySQL 8.0.46）

- 协议阶段与诊断（经真实 MySQL 8.0.46 校准并锁死阶段，去除旧脚本“Prepare 或 Execute 任一即可”的宽松回退）：
  - `COM_QUERY`（`SELECT ABS() AS v`、`SELECT ABS(1, 2) AS v`）严格在 `com_query` 阶段拒绝；
  - `COM_STMT_PREPARE`（`SELECT ABS() AS v`、`SELECT ABS(1, 2) AS v`、`SELECT ABS(?, ?) AS v`、`SELECT ABS(CAST(? AS SIGNED), CAST(? AS SIGNED)) AS v`）**全部严格在 `com_stmt_prepare` 阶段拒绝**（与 MySQL 8.0.46 完全一致，绝不推迟到 `COM_STMT_EXECUTE`）；
  - 全部返回 `error_code = 1582`、SQLSTATE `42000`（明确排除语法错 `1064` 与未知函数 `1305`）、`column_count = 0`、`row_count = 0`；
  - 显式 `BEGIN` 内 `SELECT ABS() AS v` 返回 `tx_com_query` `1582/42000`（期间 PG 侧 `int4`/`int8` 正常返回 `7`、`NULL`、`WHERE 1=0`），`ROLLBACK` 后 MySQL 常量与预存准备语句均立即恢复。
- 失败前后与恢复列定义：`catalog="def"`, `schema=""`, `table=""`, `org_table=""`, `name="v"`, `org_name=""`, `type_code=8`（`MYSQL_TYPE_LONGLONG`）, `(flags & MYSQL_UNSIGNED_FLAG) == 0`（有符号）, `(flags & MYSQL_BINARY_FLAG) != 0`（`0x80`）, `charset=63`, `decimals=0`，与 MySQL 8.0.46 核心语义一致且失败前后零漂移。
- 如实记录的 AsterSQL/TiDB 与 MySQL 8.0.46 实测差异（绝不伪报相等）：
  1. 错误消息前缀与函数名大小写：`[expression:1582]Incorrect parameter count in the call to native function 'abs'`（AsterSQL/TiDB）vs `Incorrect parameter count in the call to native function 'ABS'`（MySQL 8.0.46），已在 `events.jsonl` 的 `exact_message_match = false` 中透明记录。
  2. 显示长度 `length`：`22`（AsterSQL/TiDB）vs `21`（MySQL 8.0.46），已在 `metadata_deltas` 中透明记录。
  3. 准备语句 `COM_STMT_EXECUTE` 告警计数：普通 `COM_QUERY` 均为 `warnings = 0`、`SHOW WARNINGS = []`；准备语句 `COM_STMT_EXECUTE` 遵循 Go TiDB `PhysicalTableDual` 计划缓存策略，输出 1 条 `Warning 1105: skip prepared plan-cache: get a TableDual plan`（`local_warnings = 1` vs `ref_warnings = 0`），经 `SHOW WARNINGS` 逐行核对确认零数据/类型/溢出告警，并在 `warnings_delta` 中显式记录。

## 运行期实测证据（2026-12-30）

### 验证执行记录

- 代码基线：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）
- `PG_LIBPQ_LIBRARY`：`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq_version = 180000`）
- 参考环境：本机隔离临时目录 `/tmp/pg20_ref_t17.*` 启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46（测试后经 `trap` 停服并删除临时目录，无 DSN/口令落盘）
- 实际命令、槽位与结果：
  1. 改动前基线观测（无参考，槽位 `slot-1`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`）：
     `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_arity -- --exact --nocapture --test-threads=1`
     - 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（耗时 `0.73s`；暴露旧脚本 `assertions = 0`、`ref_replayed_unique = 0`、probe/cleanup 混入 business、MySQL 准备阶段未锁死且未覆盖失败前 `-7` 基线与预存语句重绑）
  2. 补齐断言与四端差分后首次运行（PG 18.4 + MySQL 8.0.46，槽位 `slot-1`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`）：
     `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_arity -- --exact --nocapture --test-threads=1`
     - 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（耗时 `2.22s`）
  3. 关联协议契约测试（槽位 `slot-1`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`）：
     - `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg_function_01 -- --exact --nocapture --test-threads=1` → 退出码 `0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（耗时 `0.61s`）
     - `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg_function_01_mysql -- --exact --nocapture --test-threads=1` → 退出码 `0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（耗时 `0.57s`）
  4. 同输入重复复验运行（PG 18.4 + MySQL 8.0.46，槽位 `slot-1`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`）：
     `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_arity -- --exact --nocapture --test-threads=1`
     - 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（耗时 `2.48s`）

### 有效计数、清理与缺口汇总（交大计划 21 消费）

| 指标 | 首次完整运行 | 同输入重复复验 | 说明 |
| --- | --- | --- | --- |
| `passed` / `unique` / `raw_case_records` | `19` / `19` / `19` | `19` / `19` / `19` | `duplicate_case_ids = []`（15 业务 + 3 探测 + 1 清理） |
| 有效唯一业务场景数（`business_unique`） | `15` | `15` | `{pg_simple_and_extended, pg_explicit_tx, mysql_query_prepare_tx, interleave_P_M_P, interleave_M_P_M} × {default, 3.0, 3.2}` |
| 本地通过唯一业务数（`local_passed_unique`） | `15` | `15` | 全部 15 项本地双入口断言通过 |
| 已重放双端参考唯一业务数（`reference_replayed_unique`） | `15` | `15` | PG 18.4 + MySQL 8.0.46 真实双端协议重放全部通过 |
| 非目标 PG 版本参考且清理通过数（`non_target_pg_diff_and_cleanup_unique`） | `15` | `15` | PG `180004` + MySQL `8.0.46` + 独立清理验证 |
| 完整精确参考（PG 18.6 + MySQL 8）且清理通过数（`full_diff_and_cleanup_unique`） | `0` | `0` | 本机缺失 PG `180006` 精确参考实例，绝不降级伪报 |
| 阶段事件数（`stage_event_count`） | `3` | `3` | `events.jsonl` 共 22 行（3 stage + 19 case），脱敏检查通过 |
| 实测断言数（`assertion_count`） | `21850` | `21850` | 由 `CoexistHarness.check` 与 ABS 共用比较函数真实累计 |
| 失败 / 超时 / 跳过 / 清理错误 | `0` / `0` / `0` / `0` | `0` / `0` / `0` / `0` | `failed = false`，`cleanup_errors = []` |
| 停服前资源基线期限与实测 | `5000ms` / `0ms` | `5000ms` / `0ms` | `running_workers=0`, `open_contexts=0`, `active_executing_queries=0`, `copy_out_active_sessions=0`, `table/query_guards=0/0`, `resource_counts=[0,0,1]`（待 join 瞬态） |
| 停服后资源与双监听释放 | `[0, 0, 0]` / 双监听已关闭 | `[0, 0, 0]` / 双监听已关闭 | `pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 删除并查 `information_schema.schemata` 确认消失 |

### 缺口

1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：本机 Homebrew PostgreSQL 18 为 `18.4`（`180004`），已在 PG 18.4 与 MySQL 8.0.46 完成全部四端差分重放、精确阶段锁死与清理验收；待提供 PostgreSQL `18.6`（`180006`）参考实例时用同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 15`。
2. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不替代 RealTiKV 持久化验证（范围外）。

### 脱敏原始证据索引

- 改动前基线观测（无参考）：`target/pg20-coexist-pg20_17_abs_arity-98719_61696_1-1798649467061/`
- 首次完整双端参考运行：`target/pg20-coexist-pg20_17_abs_arity-919_61907_1-1798649679980/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 同输入重复复验运行：`target/pg20-coexist-pg20_17_abs_arity-2210_62097_1-1798649784808/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，验证新证据目录、新库对象、0 清理错误与脱敏合规）
