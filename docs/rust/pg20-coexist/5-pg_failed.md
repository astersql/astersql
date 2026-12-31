# 任务 5：PG 失败事务不污染 MySQL（`pg20_coexist_pg_failed`）

验证状态：已完成本地与 PG 18.4 / MySQL 8.0.46 参考差分及清理验收（保留 PG 18.6 精确版本缺口，绝不降级伪报）

## 测试入口与产物

- Rust 集成测试入口：`pkg/server/pg_client_integration_test.rs::pg20_coexist_pg_failed`（Rust `task_id = "pg20_05_pg_failed"`）
- 公共 Rust 探针：`pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe`
- 共享双入口夹具：`pkg/server/testdata/pg20_coexist_common.py`
- Python 协议采集脚本：`pkg/server/testdata/pg20_coexist_05_pg_failed.py`
- 计划来源：`.plans/2026-12-30-postgresql18-双方言验收补证/plan.md` 与 `5-PG失败事务不污染MySQL.md`
- 聚焦验证命令（领取 Cargo 共享槽位后执行）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_pg_failed -- --exact --nocapture --test-threads=1
  ```

## 冻结输入

- 同 Server 双入口实例：同一 `Server` 同时暴露 PostgreSQL 与 MySQL 临时 TCP listener，共享 `Domain`（存储模式：`CreateAnalyzeSession` 测试存储，不冒充 RealTiKV）；运行期采集并记录 `server_pid`、`pg_port`、`mysql_port`、`pg_backend_pid`、`mysql_connection_id`、`git_sha`、`git_dirty`、编码、时区、`search_path`、`sql_mode`、协议与实际隔离级别。
- 唯一对象夹具：
  - 业务库 `D`、哨兵库 `E`，均含表 `t (id INT PRIMARY KEY, v INT)`；清理守卫在首个 `CREATE DATABASE` 之前登记，逐个记录创建对象并在停服后于事务外 `DROP DATABASE IF EXISTS` 且查询 `information_schema.schemata` 确认消失。
  - 初态：`D.t` 为 `[(1, 10)]`，哨兵 `E.t` 为 `[(1, 90)]`。
  - 对象映射核验：PG 连接 A 指定 `dbname=D`，`SELECT current_database(), current_schema(), current_user` 返回 `(D, public, root)`，`SHOW search_path` 记录搜索路径，`information_schema.tables` 验证 `D.t` 与 `E.t`，`public.t` 精确映射至 MySQL `D.t` 且不影响 `E.t`。
- 隔离级别与事务边界：
  - PG 连接 A：`SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED`，回读 `SHOW transaction_isolation` = `read committed`，初始事务状态 `I`，记录初始 `SHOW TimeZone`。
  - MySQL 连接 M：`SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED` + `SET autocommit = 1`，回读 `SELECT @@transaction_isolation, @@autocommit` = `('READ-COMMITTED', '1')`，记录初始 `@@time_zone` 以便阶段轮换后还原。
  - 每一步均在前一响应完成后执行；观察者 M 发出新的自动提交 `COM_QUERY`（含 `SELECT id, v FROM <限定表> ORDER BY id`）与 `COM_STMT_PREPARE/EXECUTE` 读取，并轮换 `SET SESSION time_zone`（`+00:00` → `+01:00` → `+02:00` → `+00:00` → 恢复原值），同时核查 PG 侧 `SHOW TimeZone` 不受 MySQL 时区轮换污染。
- 协议覆盖矩阵：
  - libpq 路径覆盖 `h.protocol_modes()`（`default`、`3.0`、`3.2`，libpq 18.0 `libpq_version = 180000`），含 Simple Q、文本 `PQexecParams` 与二进制 `PQexecParams`（均以 wire `Sync` 结束）。
  - Raw wire Describe 探测覆盖 `PROTOCOL_VERSION_30`（3.0）与 `PROTOCOL_VERSION_32`（3.2），记为 `category="probe"`，不计入有效业务数。
  - Raw wire Extended + 独立 `Sync` 路径覆盖 `PROTOCOL_VERSION_30`（3.0）与 `PROTOCOL_VERSION_32`（3.2），连续两次显式发送独立 `Sync`（`b"S"`）帧验证失败事务态 `E` 不被清除。

## 逐方言预期值、元数据、错误链与阶段断言

1. **PG Wire Describe 探测（`pg_failed_wire_describe_{3.0,3.2}`，`category="probe"`）**
   - `Parse` + `Describe('S')`：`UPDATE public.t SET v = $1::int4 WHERE id = $2::int4` 与 `INSERT INTO public.t (id, v) VALUES ($1::int4, $2::int4)` 返回 `ParameterDescription = [23, 23]` 与 `NoData`；`SELECT v FROM public.t WHERE id = $1::int4` 返回 `ParameterDescription = [23]` 与 `RowDescription(name="v", oid=23, size=4)`；随后 `Close('S', ...)` + `Sync` 清理命名语句。
2. **libpq 失败事务与恢复路径（`pg_failed_libpq_{default,3.0,3.2}`，`category="business"`）**
   - 阶段：`init_and_mapping` → `stage1_begin_write_13` → `stage2_dup_pk_23505` → `stage3_simple_select_25P02` → `stage4_extended_sync_25P02` → `stage5_rollback_and_recover` → `stage6_independent_observer_and_restore`。
   - 阶段 1（写 13）：A `BEGIN`（`T`）后执行 `UPDATE public.t SET v = 13 WHERE id = 1`（`PGRES_COMMAND_OK`、`UPDATE 1`、`cmd_tuples = "1"`），A 有序行读 `[(1, 13)]`、Simple 读 `13`、二进制 `PQexecParams` 读 `0000000d`；M 经有序 `COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE` 读 `D.t = 10`、`E.t = 90`，并设置 `SET SESSION time_zone = '+00:00'` 生效；PG `SHOW TimeZone` 保持原值。
   - 阶段 2（首错 `23505`）：A 执行 `INSERT INTO public.t (id, v) VALUES (1, 99)` → `PGRES_FATAL_ERROR`，SQLSTATE `C == "23505"`、非空错误消息、无伪成功行/列/命令标签，`pg_tx_status(A) == "E"`；冻结保存 `first_error`（阶段 `stage2_dup_pk_23505`，`sqlstate = "23505"`）；M 读 `D.t = 10`（`COM_QUERY` + `COM_STMT`）、`E.t = 90` 并切至 `'+01:00'`。
   - 阶段 3（失败态 Simple SELECT `25P02`）：A 执行 `SELECT v FROM public.t WHERE id = 1` → `PGRES_FATAL_ERROR`，SQLSTATE `C == "25P02"`、无伪成功帧，`pg_tx_status(A) == "E"`，断言 `first_error` 仍为 `23505` 未被覆盖；M 读 `D.t = 10`、`E.t = 90` 并切至 `'+02:00'`。
   - 阶段 4（失败态 Extended `PQexecParams` + Sync `25P02`）：A 分别执行文本与二进制 `PQexecParams` 查询 `SELECT v FROM public.t WHERE id = $1::int4` → 均返回 `PGRES_FATAL_ERROR`、`C == "25P02"`、无伪成功帧，`pg_tx_status(A) == "E"`，断言 `first_error` 仍为 `23505`；M 读 `D.t = 10`、`E.t = 90` 并切至 `'+00:00'`。
   - 阶段 5（`ROLLBACK` 恢复）：A 执行 `ROLLBACK`（`PGRES_COMMAND_OK`、`ROLLBACK`、`I`）；原连接 A 执行有序查询 `[(1, 10)]`、Simple 读 `10`（`oid=23`, `size=4`, `format=0`）、二进制 `PQexecParams` 读 `0000000a`，且 `SHOW TimeZone` 未受 MySQL 轮换串扰；原连接 M 经 `COM_QUERY` + `COM_STMT` 读 `D.t = 10`、`E.t = 90` 并还原初始 `@@time_zone`。
   - 阶段 6（重置前独立观察连接复核与还原）：重置前新建独立 PG / MySQL 连接核验 `[(1, 10)]`、`COUNT(*) = 1`、`tx_status = I`、`E.t = [(1, 90)]`，再显式还原 `D.t = 10, E.t = 90` 并经独立连接复核。
3. **Raw Wire Extended + 独立 `Sync` 路径（`pg_failed_raw_extended_sync_{3.0,3.2}`，`category="business"`）**
   - 阶段：`init_and_mapping` → `stage1_begin_write_13` → `stage2_dup_pk_23505` → `stage3_simple_and_extended_25P02` → `stage4_standalone_sync_stays_E` → `stage5_rollback_and_recover` → `stage6_independent_observer_and_restore`。
   - `Q: BEGIN`（`C:BEGIN`, `Z:T`）→ Extended `Parse`/`Describe('S')`/`Bind`/`Execute`/`Sync` 更新 `v = 13`（`ParameterDescription=[23,23]`, `NoData`, `C:UPDATE 1`, `Z:T`）并回读 `[(1, 13)]` → M 核验（`D.t = 10`, `E.t = 90`, `'+00:00'`）。
   - Extended `Parse`/`Bind`/`Execute`/`Sync` 重复主键插入 `(1, 99)` → `ErrorResponse(C="23505")`、无 `CommandComplete`/`DataRow` 伪成功帧且 `ReadyForQuery == 'E'`；保存 `first_error` → M 核验（`'+01:00'`）。
   - 失败态 Simple `Q: SELECT` 与 Extended `Parse`/`Bind`/`Execute`/`Sync` 查询 → 均返回 `ErrorResponse(C="25P02")`、无 `DataRow`/`CommandComplete` 且 `ReadyForQuery == 'E'`，断言 `first_error` 未被覆盖 → M 核验（`'+02:00'`）。
   - 连续两次发送独立 `Sync`（`b"S"`）帧 → 两次均精确返回 `[('Z', 'E')]`（`Sync` 不得清除失败事务态 `E`）→ M 核验（`'+00:00'`）。
   - `Q: ROLLBACK`（`C:ROLLBACK`, `Z:I`）→ `Close('S', ...)` + `Sync` 释放命名语句 → 原连接 A 查询有序行 `[(1, 10)]` 与 `SELECT v` 返回 `RowDescription(name="v", oid=23, size=4, format=0)`、`DataRow([b"10"])`、`C:SELECT 1`、`Z:I` 且 `SHOW TimeZone` 未受污染；M 读 `10` / `90` 并还原 `@@time_zone`；随后经重置前/后独立连接复核。
4. **DROP 前独立连接残留校验（`pg_failed_independent_verify`，`category="cleanup"`）**
   - 在任何夹具删除前开启全新独立 PG 与 MySQL 连接，配置 READ COMMITTED，核验 `public.t` 与 `D.t` 为 `[(1, 10)]`、`COUNT(*) = 1`、MySQL 预处理读 `10`、`E.t = [(1, 90)]` 且 `pg_tx_status = I`，并调用 `mark_cleanup_verified` 标记全部 5 个业务用例清理已核验。
5. **参考端真实重放与差分**
   - PostgreSQL 18.4（`server_version_num = 180004`，隔离临时实例）：双独立连接（writer A + observer B）在专用表上重放 `BEGIN` → `UPDATE v=13`（`UPDATE 1`、`0000000d`，B 读 `10`）→ 重复主键插入（`23505`、`E`，B 读 `10`）→ Simple SELECT（`25P02`、`E`）→ Extended 文本/二进制 `PQexecParams`（`25P02`、`E`）→ `ROLLBACK`（`I`，A/B 恢复读 `10` / `0000000a`），核对命令标签、SQLSTATE 链、`tx_status` 与 `oid=23/size=4/mod=-1/format=0/attribute=2`；仅实例分配的 `table` OID 不同（local `1073742146` vs ref `16384`/`16390`），属正常对象 ID 差异。因参考版本为 `180004` 而非目标 `180006`，记为 `non_target_version_replayed`，不计入 `full_diff_and_cleanup_unique`。
   - MySQL 8.0.46（隔离临时实例）：双独立连接在专用库表上重放 `COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE` 读取及四阶段 `SET SESSION time_zone` 轮换（`+00:00` → `+01:00` → `+02:00` → `+00:00` → 恢复原值），确认会话 B 时区不受污染且 `ColumnDefinition41` 元数据完全一致（`com_query_metadata_deltas = {}`，`com_stmt_metadata_deltas = {}`）。

## 运行期实测证据（2026-12-30）

### 首次基线观测（补断言前）

- 槽位：`slot-1`（`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`）
- 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（`0.90s`）
- 发现：`task_id = "pg20_coexist_05_pg_failed"` 与 `rust_task_id = "pg20_05_pg_failed"` 不一致；`local_passed_unique = 6`（将 `pg_failed_independent_verify` 误计入 `business`）；`assertion_count = 0`（使用裸 `assert` 未通过 `h.check` 计数）；`stage_event_count = 0`；`ref_replayed_unique = 0`（参考连接仅连通未做真实重放）；缺少 MySQL `COM_STMT_PREPARE/EXECUTE`、PG 时区防串扰核验、首错不被 `25P02` 覆盖核验及重置前独立观察连接核验。
- 基线证据目录：`target/pg20-coexist-pg20_05_pg_failed-69603_57866_1-1798646597064/`

### 补断言与双参考复验执行记录

- 代码基线：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）
- Cargo 共享槽位：`slot-1`
- 绝对路径 `CARGO_TARGET_DIR`：`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`
- `PG_LIBPQ_LIBRARY`：`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq_version = 180000`）
- 参考环境：本机隔离临时目录 `/tmp/pg20_ref_t05.XXXXXX` 启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46（测试退出由 `trap` 停服并删除临时目录，已核验无残留及无 DSN/口令等敏感字段落盘）
- 实际命令（连续执行两轮）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_pg_failed -- --exact --nocapture --test-threads=1
  ```
- 退出码：`0`（Run 1 与同输入重复复验 Run 2 均退出码 `0`）
- Rust 测试数：`1 passed; 0 failed; 0 ignored; 1366 filtered out`（Run 1 耗时 `1.37s`；Run 2 耗时 `1.22s`）

### 有效计数、清理与缺口汇总（交大计划 21 消费）

| 指标 | Run 1 实测值 | Run 2（复验）实测值 | 说明 |
| --- | --- | --- | --- |
| `passed` / `unique` / `raw_case_records` | `8` / `8` / `8` | `8` / `8` / `8` | `duplicate_case_ids = []`（5 业务 + 2 wire describe 探测 + 1 清理校验） |
| 有效唯一业务场景数（`business_unique`） | `5` | `5` | `libpq_{default,3.0,3.2}` + `raw_extended_sync_{3.0,3.2}` |
| 本地通过唯一业务数（`local_passed_unique`） | `5` | `5` | 全部 5 项本地跨方言断言通过 |
| 已重放双端参考唯一业务数（`reference_replayed_unique`） | `5` | `5` | PG 18.4 双连接 + MySQL 8.0.46 双连接重放全部通过 |
| 非目标 PG 版本完整差分与清理数（`non_target_pg_diff_and_cleanup_unique`） | `5` | `5` | PG 18.4 + MySQL 8.0.46 差分及清理全通过 |
| 完整精确参考（PG 18.6 + MySQL 8）且清理通过数（`full_diff_and_cleanup_unique`） | `0` | `0` | 本机仅有 PG `180004`，缺失精确 PG `180006` |
| 阶段事件数（`stage_event_count`） | `37` | `37` | `events.jsonl` 共 45 行（37 stage + 8 case） |
| 实测断言数（`assertion_count`） | `1714` | `1714` | 由 `CoexistHarness.check` 真实累计 |
| 失败 / 超时 / 跳过 / 清理错误 | `0` / `0` / `0` / `0` | `0` / `0` / `0` / `0` | `failed = false`，`cleanup_errors = []` |
| 停服前资源归零期限与实测 | 期限 `5000ms` / 实测 `0ms` | 期限 `5000ms` / 实测 `0ms` | `resource_counts = [0, 0, 1]`，`copy_out_active_sessions = 0`，`table/query_guards = 0/0` |
| 停服后资源与双监听释放 | `[0, 0, 0]` / 双监听已关闭 | `[0, 0, 0]` / 双监听已关闭 | `pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 删除并查 `information_schema.schemata` 确认消失 |

### 缺口

1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：本机 Homebrew PostgreSQL 18 为 `18.4`（`180004`），已在 PG 18.4 与 MySQL 8.0.46 完成真实双端重放，待提供 PostgreSQL `18.6`（`180006`）参考实例时用同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 5`。
2. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不替代 RealTiKV 持久化验证（范围外）。

### 脱敏原始证据索引

- 补断言前首次基线运行：`target/pg20-coexist-pg20_05_pg_failed-69603_57866_1-1798646597064/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 首次完整双端参考运行（Run 1）：`target/pg20-coexist-pg20_05_pg_failed-71260_58085_1-1798646804820/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 同输入重复复验运行（Run 2）：`target/pg20-coexist-pg20_05_pg_failed-71330_58129_1-1798646806689/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，验证重复执行自动分配新目录与独立库且清理错误为 `0`）
