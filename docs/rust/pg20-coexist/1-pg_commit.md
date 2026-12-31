# 任务 1：PG 提交对 MySQL 可见（`pg20_coexist_pg_commit`）

验证状态：已完成本地与 PG 18.4 / MySQL 8.0.46 参考差分及清理验收（保留 PG 18.6 精确版本缺口，绝不降级伪报）

## 测试入口与产物

- Rust 集成测试入口：`pkg/server/pg_client_integration_test.rs::pg20_coexist_pg_commit`（Rust `task_id = "pg20_01_pg_commit"`）
- 公共 Rust 探针：`pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe`
- 共享双入口夹具：`pkg/server/testdata/pg20_coexist_common.py`
- Python 协议采集脚本：`pkg/server/testdata/pg20_coexist_01_pg_commit.py`
- 计划来源：`.plans/2026-12-30-postgresql18-双方言验收补证/plan.md` 与 `1-PG提交对MySQL可见.md`
- 聚焦验证命令（领取 Cargo 共享槽位后执行）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_pg_commit -- --exact --nocapture --test-threads=1
  ```

## 冻结输入

- 同 Server 双入口实例：同一 `Server` 同时暴露 PostgreSQL 与 MySQL 临时 TCP listener，共享 `Domain`（存储模式：`CreateAnalyzeSession` 测试存储，不冒充 RealTiKV）；运行期采集并记录 `server_pid`、`pg_port`、`mysql_port`、`pg_backend_pid`、`mysql_connection_id`、`git_sha`、`git_dirty`、编码、时区、`search_path`、`sql_mode`、协议与实际隔离级别。
- 唯一对象夹具：
  - 业务库 `D`、哨兵库 `E`，均含表 `t (id INT PRIMARY KEY, v INT)`；清理守卫在首个 `CREATE DATABASE` 之前登记，逐个记录创建对象并在停服后于事务外 `DROP DATABASE IF EXISTS` 且查询 `information_schema.schemata` 确认消失。
  - 初态：`D.t` 为 `[(1, 10)]`，哨兵 `E.t` 为 `[(1, 90)]`。
  - 对象映射核验：PG 连接 A 指定 `dbname=D`，`SELECT current_database(), current_schema(), current_user` 返回 `(D, public, root)`，`SHOW search_path` 记录搜索路径，`information_schema.tables` 验证 `D.t` 与 `E.t`，`public.t` 精确映射至 MySQL `D.t` 且不影响 `E.t`。
- 隔离级别与事务边界：
  - PG 连接 A：`SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED`，回读 `SHOW transaction_isolation` = `read committed`，初始事务状态 `I`。
  - MySQL 连接 M：`SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED` + `SET autocommit = 1`，回读 `SELECT @@transaction_isolation, @@autocommit` = `('READ-COMMITTED', '1')`。
  - 每一步均在前一响应完成后执行；观察者 M 发出新的自动提交 `COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE` 读取，不使用 sleep 或旧 RR 快照；按阶段记录 `SELECT id, v FROM <限定表> ORDER BY id` 完整有序行。
- 协议覆盖矩阵：
  - `h.protocol_modes()`：`default`、`3.0`、`3.2`（libpq 18.0，`libpq_version = 180000`）。
  - Raw wire Describe 覆盖：`PROTOCOL_VERSION_30`（3.0）与 `PROTOCOL_VERSION_32`（3.2），记为 `category="probe"`，不计入有效业务数。

## 逐方言预期值、元数据与阶段断言

1. **PG Wire Describe 探测（`pg_commit_wire_describe_{3.0,3.2}`，`category="probe"`）**
   - `Parse` + `Describe('S')`：`UPDATE public.t SET v = $1::int4 WHERE id = $2::int4` 返回 `ParameterDescription = [23, 23]` 与 `NoData`；`SELECT v FROM public.t WHERE id = $1::int4` 返回 `ParameterDescription = [23]` 与 `RowDescription(name="v", oid=23, size=4)`。
2. **Simple Q 路径（`pg_commit_simple_{default,3.0,3.2}`，`category="business"`）**
   - 阶段：`init_and_mapping` → `begin_and_update` → `uncommitted_observe` → `commit_and_post_commit_observe` → `independent_observer_and_restore`。
   - A 执行 `BEGIN`（`T`）并 `UPDATE public.t SET v = 11 WHERE id = 1`（`PGRES_COMMAND_OK`、`UPDATE 1`、`cmd_tuples = "1"`）。
   - 未提交前：A 读 `public.t` 得 `[(1, 11)]`；M 经 `COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE` 均得 `[(1, 10)]`。
   - `COMMIT`（`I`）后：A 与 M（普通及预处理）均得 `[(1, 11)]`，哨兵 `E.t = [(1, 90)]`。
   - 重置前新建独立 PG / MySQL 观察连接确认已提交 `[(1, 11)]` / `[(1, 90)]`，再还原 `D.t = 10` 并经独立连接复核 `[(1, 10)]` / `[(1, 90)]`。
3. **Parameterized Extended Prepared 路径（`pg_commit_extended_prepared_{default,3.0,3.2}`，`category="business"`）**
   - `PQprepare` + `PQdescribePrepared`：`UPDATE public.t SET v = $1::int4 WHERE id = $2::int4`（`param_types=[23, 23]`）与 `SELECT v FROM public.t WHERE id = $1::int4`（`param_types=[23]`）。
   - `BEGIN` 后 `PQexecPrepared` 绑定 `("11", "1")` 写入；A 文本（`"11"`）与二进制（`0000000b`）回读一致且与 `PQdescribePrepared` 的 `name/oid/size/mod/table/attribute` 一致；M 普通与预处理均读 `10`。
   - `COMMIT` 后两端均读 `11`，新建独立观察连接确认后再以新 `BEGIN..COMMIT` 重新绑定 `("10", "1")` 还原并复核。
4. **Parameterized Extended `PQexecParams` 二进制路径（`pg_commit_extended_exec_params_binary_{default,3.0,3.2}`，`category="business"`）**
   - `PQexecParams` 显式 `[23, 23]` + 二进制 `[!i(11), !i(1)]` 在 `BEGIN` 中写入；A 二进制回读 `0000000b`（11），M 普通与预处理均读 `10`；`COMMIT` 后两端均读 `11`，新建独立观察连接确认后再二进制重绑 `(10, 1)` 还原并复核。
5. **参考端真实重放与差分**
   - PostgreSQL 18.4（`server_version_num = 180004`，隔离临时实例）：双独立连接（writer A + observer B）在专用表上重放 Simple、`PQprepare`/`PQdescribePrepared`/`PQexecPrepared` 与二进制 `PQexecParams`，核对命令标签（`UPDATE 1`/`COMMIT`）、`cmd_tuples="1"`、可见性转换与 `oid=23/size=4/mod=-1/attribute=2`；仅实例分配的 `table` OID 不同（local `1073742146` vs ref `16384`），属正常对象 ID 差异。因参考版本为 `180004` 而非目标 `180006`，记为 `non_target_version_replayed`，不计入 `full_diff_and_cleanup_unique`。
   - MySQL 8.0.46（隔离临时实例）：专用库表重放 `COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE`，`type_code=0x03`、`charset=63`、`decimals=0`、`length`、`flags`、`warnings=0` 与值完全一致（`com_query_metadata_deltas = {}`，`com_stmt_metadata_deltas = {}`）。

## 运行期实测证据（2026-12-30）

### 准备与既有编译问题单列

本轮首次构建 `astersql-server --lib` 测试目标时遇到工作区既有未提交代码的编译失败（与本场景行为无关，已做最小修复以打通编译，保留全部原断言）：
- `pkg/session/runtime/dml.rs:6582`：`bytea_text_input` 返回 `PgByteaError` 元组结构体而非二元组，修正 `.map_err(|e| super::pg_schema::namespace_error(e.0, e.1))`。
- `pkg/server/pg_extended.rs:1945`：`Extended` 实现 `Drop` 后不可使用 `..Self::default()` 结构体更新语法，改为先构造 `Self::default()` 再赋 `startup_epoch_micros`。
- `pkg/server/pg_conn.rs:2217`：`workers.shrink_to(workers.len().max(16))` 同语句可变/不可变借用冲突，提取 `target_cap`。
- `pkg/server/pg_copy.rs:8651,8865,9711,10282`：`CopyOutSocket::enter` 失败分支在匹配临时值存活期重复借用 `socket`，将 `socket.mark_framing_broken()` 收口到 `CopyOutSocket::enter` 错误返回前。
- `pkg/server/pg_conn_test.rs` / `pkg/server/pg_transaction_test.rs` / `pkg/server/pg_dml_test.rs` / `pkg/server/pg_types_test.rs`：`DualServerGuard`、`Copy14ServiceGuard` 适配 `Arc<Server>` / `Arc<PgService>`；3 处 `(frames, frames.len() as u64)` 提前取长度；`pg_dml_test.rs` 2 处 `pg10_rows` 断言改用 `text_row(...)`。

### 验证执行记录

- 代码基线：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）
- Cargo 共享槽位：`slot-1`
- 绝对路径 `CARGO_TARGET_DIR`：`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`
- `PG_LIBPQ_LIBRARY`：`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq_version = 180000`）
- 参考环境：本机隔离临时目录启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46（测试后停服并清除临时目录，无 DSN/口令落盘）
- 实际命令：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_pg_commit -- --exact --nocapture --test-threads=1
  ```
- 退出码：`0`（首次与同输入重复复验两次均退出码 `0`）
- Rust 测试数：`1 passed; 0 failed; 0 ignored; 1366 filtered out`（耗时 `1.54s`）

### 有效计数、清理与缺口汇总（交大计划 21 消费）

| 指标 | 实测值 | 说明 |
| --- | --- | --- |
| `passed` / `unique` / `raw_case_records` | `12` / `12` / `12` | `duplicate_case_ids = []`（9 业务 + 2 wire describe 探测 + 1 清理状态） |
| 有效唯一业务场景数（`business_unique`） | `9` | `simple` / `extended_prepared` / `extended_exec_params_binary` × `default` / `3.0` / `3.2` |
| 本地通过唯一业务数（`local_passed_unique`） | `9` | 全部 9 项本地跨方言断言通过 |
| 已重放双端参考唯一业务数（`reference_replayed_unique`） | `9` | PG 18.4 双连接 + MySQL 8.0.46 协议重放全部通过 |
| 完整精确参考（PG 18.6 + MySQL 8）且清理通过数（`full_diff_and_cleanup_unique`） | `0` | 本机仅有 PG `180004`，缺失精确 PG `180006` |
| 阶段事件数（`stage_event_count`） | `41` | `events.jsonl` 共 53 行（41 stage + 12 case） |
| 实测断言数（`assertion_count`） | `1088` | 由 `CoexistHarness.check` 真实累计 |
| 失败 / 超时 / 跳过 / 清理错误 | `0` / `0` / `0` / `0` | `failed = false`，`cleanup_errors = []` |
| 停服前资源归零期限与实测 | 期限 `5000ms` / 实测 `0ms` | `resource_counts = [0, 0, 1]`，`copy_out_active_sessions = 0`，`table/query_guards = 0/0` |
| 停服后资源与双监听释放 | `[0, 0, 0]` / 双监听已关闭 | `pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 删除并查 `information_schema.schemata` 确认消失 |

### 缺口

1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：本机 Homebrew PostgreSQL 18 为 `18.4`（`180004`），已在 PG 18.4 与 MySQL 8.0.46 完成真实双端重放，待提供 PostgreSQL `18.6`（`180006`）参考实例时用同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 9`。
2. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不替代 RealTiKV 持久化验证（范围外）。

### 脱敏原始证据索引

- 首次完整双端参考运行：`target/pg20-coexist-pg20_01_pg_commit-68647_55990_1-1798645010704/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 同输入重复复验运行：`target/pg20-coexist-pg20_01_pg_commit-68946_56073_1-1798645070980/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，验证重复执行自动分配新目录与独立库且清理错误为 `0`）
