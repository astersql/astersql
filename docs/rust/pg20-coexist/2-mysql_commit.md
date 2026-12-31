# 任务 2：MySQL 提交对 PG 可见（`pg20_coexist_mysql_commit`）

验证状态：已完成本地与 MySQL 8.0.46 / PG 18.4 双端参考差分及清理验收（保留 PG 18.6 精确版本缺口，绝不降级伪报）

## 测试入口与产物

- Rust 集成测试入口：`pkg/server/pg_client_integration_test.rs::pg20_coexist_mysql_commit`（Rust `task_id = "pg20_02_mysql_commit"`）
- 公共 Rust 探针：`pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe`
- 共享双入口夹具：`pkg/server/testdata/pg20_coexist_common.py`
- Python 协议采集脚本：`pkg/server/testdata/pg20_coexist_02_mysql_commit.py`
- 计划来源：`.plans/2026-12-30-postgresql18-双方言验收补证/plan.md` 与 `2-MySQL提交对PG可见.md`
- 聚焦验证命令（领取 Cargo 共享槽位后执行）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_mysql_commit -- --exact --nocapture --test-threads=1
  ```

## 冻结输入

- 同 Server 双入口实例：同一 `Server` 同时暴露 PostgreSQL 与 MySQL 临时 TCP listener，共享 `Domain`（存储模式：`CreateAnalyzeSession` 测试存储，不冒充 RealTiKV）；运行期采集并记录 `server_pid`、`pg_port`、`mysql_port`、`pg_backend_pid`、`mysql_connection_id`、`git_sha`、`git_dirty`、编码、时区、`search_path`、`sql_mode`、协议与实际隔离级别。
- 唯一对象夹具：
  - 业务库 `D`、哨兵库 `E`，均含表 `t (id INT PRIMARY KEY, v INT)`；清理守卫在首个 `CREATE DATABASE` 之前登记，逐个记录创建对象并在停服后于事务外 `DROP DATABASE IF EXISTS` 且查询 `information_schema.schemata` 确认消失。
  - 初态：`D.t` 为 `[(1, 10)]`，哨兵 `E.t` 为 `[(1, 90)]`。
  - 对象映射核验：PG 连接 A 指定 `dbname=D`，`SELECT current_database(), current_schema(), current_user` 返回 `(D, public, root)`，`SHOW search_path` 记录搜索路径，`information_schema.tables` 验证 `D.t` 与 `E.t`，`public.t` 精确映射至 MySQL `D.t` 且不影响 `E.t`。
- 隔离级别与事务边界：
  - PG 连接 A：`SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED`，回读 `SHOW transaction_isolation` = `read committed`，初始及每次观察前后事务状态均为 `I`（不沿用旧快照，每次发新自动提交查询或重新 Bind）。
  - MySQL 连接 M：`SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED` + `SET autocommit = 1`，回读 `SELECT @@transaction_isolation, @@autocommit` = `('READ-COMMITTED', '1')`。
  - 每一步均在前一响应完成后执行；按阶段记录 `SELECT id, v FROM <限定表> ORDER BY id` 完整有序行。
- 协议覆盖矩阵：
  - `h.protocol_modes()`：`default`、`3.0`、`3.2`（libpq 18.0，`libpq_version = 180000`）。
  - PG 观察路径：Simple Q、`PQexecParams` 文本 (`format=0`)、`PQexecParams` 二进制 (`format=1`)、`PQprepare` + `PQdescribePrepared` + `PQexecPrepared` 重新 Bind（文本/二进制）。
  - MySQL 写入路径：`COM_QUERY` 与 `COM_STMT_PREPARE` / `COM_STMT_EXECUTE`（`MYSQL_TYPE_LONG` 参数）+ `COM_STMT_CLOSE`。
  - Raw wire Describe 覆盖：`PROTOCOL_VERSION_30`（3.0）与 `PROTOCOL_VERSION_32`（3.2），记为 `category="probe"`，不计入有效业务数。

## 逐方言预期值、元数据与阶段断言

1. **PG Wire Describe 探测（`mysql_commit_wire_describe_{3.0,3.2}`，`category="probe"`）**
   - `Parse` + `Describe('S')`：`SELECT v FROM public.t WHERE id = $1::int4` 返回 `ParameterDescription = [23]` 与 `RowDescription(name="v", oid=23, size=4)`；`SELECT id, v FROM public.t ORDER BY id` 返回 `ParameterDescription = []` 与 `RowDescription([id:int4, v:int4])`。
2. **MySQL `COM_QUERY` 写入路径（`mysql_commit_com_query_{default,3.0,3.2}`，`category="business"`）**
   - 阶段：`init_and_mapping` → `begin_and_update` → `uncommitted_observe` → `commit_and_post_commit_observe` → `independent_observer_and_restore`。
   - M 执行 `BEGIN`（`status_flags = 0x0003`，含 `SERVER_STATUS_IN_TRANS`、`warnings = 0`）与 `UPDATE \`D\`.t SET v = 11 WHERE id = 1`（`affected_rows = 1`、`status_flags = 0x0003`、`warnings = 0`）。
   - 未提交前：M 读 `D.t` 得 `[(1, 11)]`（`in_trans = true`）；PG A（`I`）经 Simple Q、`PQexecParams` 文本、`PQexecParams` 二进制（保存 `raw_hex = "0000000a"`）及 `PQexecPrepared` 重新 Bind 二进制（`0000000a`）均得 `10`，完整有序行 `[(1, 10)]`。
   - `COMMIT`（`status_flags = 0x0002`，`SERVER_STATUS_IN_TRANS` 清除、`warnings = 0`）后：PG A 经 Simple Q、`PQexecParams` 文本/二进制（保存 `raw_hex = "0000000b"`）及 `PQexecPrepared` 文本/二进制（`0000000b`）均得 `11`，完整有序行 `[(1, 11)]`；M 读 `[(1, 11)]`（`in_trans = false`）；哨兵 `E.t = [(1, 90)]`。
   - 还原前新建独立 PG / MySQL 观察连接验证已提交状态 `[(1, 11)]`（含二进制 `0000000b`）/ `[(1, 90)]`，随后还原 `D.t = 10` 并经独立新连接复核 `[(1, 10)]`（`0000000a`）/ `[(1, 90)]`。
3. **MySQL `COM_STMT_PREPARE` / `COM_STMT_EXECUTE` + `COM_STMT_CLOSE` 写入路径（`mysql_commit_com_stmt_{default,3.0,3.2}`，`category="business"`）**
   - M 预处理 `UPDATE \`D\`.t SET v = ? WHERE id = ?`（`num_params = 2`、`warnings = 0`）与 `SELECT v FROM \`D\`.t WHERE id = ?`（`num_params = 1`、`num_columns = 1`、`warnings = 0`）。
   - M `BEGIN`（`0x0003`）后以 `MYSQL_TYPE_LONG` 参数 `(11, 1)` 执行预处理更新（`affected_rows = 1`、`status_flags = 0x0003`、`warnings = 0`）；M 预处理查询与有序行均读 `11`（`in_trans = true`）；PG A（Simple Q、Extended 文本、Extended 二进制 `0000000a`、Prepared 重新 Bind 二进制 `0000000a`）均读 `10`。
   - M `COMMIT`（`0x0002`）后：PG A 全部四类路径均读 `11`（二进制 `0000000b`）；M 预处理查询与普通查询均读 `11`（`in_trans = false`）；哨兵 `E.t = [(1, 90)]`。
   - 新建独立观察连接验证已提交状态 `[(1, 11)]`（`0000000b`）/ `[(1, 90)]` 后，M 在新 `BEGIN..COMMIT` 中重新绑定 `(10, 1)` 执行 `COM_STMT_EXECUTE`（`affected_rows = 1`）还原，再执行 `COM_STMT_CLOSE` 与 `COM_PING` 核验连接健康，并经独立新连接复核 `[(1, 10)]`（`0000000a`）/ `[(1, 90)]`。
4. **参考端真实重放与差分**
   - MySQL 8.0.46（隔离临时实例）：双独立连接（writer M1 + observer M2）在专用库表上重放 `COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE/CLOSE` 完整事务轨迹；`affected_rows = 1`、`status_flags` 事务位转换（local `begin=3, update=3, commit=2` vs ref `begin=3, update=3, commit=2`）、`warnings = 0` 与 `ColumnDefinition41` 全部字段（`name="v"`、`type_code=0x03`、`charset=63`、`decimals=0`、`length`、`flags`）完全一致（`column_metadata_deltas = {}`）；退出 `finally` 删除专用库并查 `information_schema.schemata` 确认消失。
   - PostgreSQL 18.4（`server_version_num = 180004`，隔离临时实例）：专用表重放 Simple Q、`PQexecParams` 文本/二进制与 `PQprepare`/`PQdescribePrepared`/`PQexecPrepared`，核对 `0000000a`/`0000000b` 二进制载荷、命令标签、`cmd_tuples` 与 `name="v"/oid=23/size=4/mod=-1/attribute=2` 完全一致；仅实例分配的 `table` OID 不同（local `1073742146` vs ref `16384`），属正常对象 ID 差异；退出 `finally` 删除专用表并查 `pg_tables` 确认消失。因参考版本为 `180004` 而非目标 `180006`，记为 `non_target_version_replayed`，不计入 `full_diff_and_cleanup_unique`。

## 运行期实测证据（2026-12-30）

### 首次基线观测（补断言前）

- 槽位：`slot-1`（`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`），无参考端环境变量，退出码 `0`（`1 passed; 0 failed; 0 ignored; 1366 filtered out`）。
- 检出基线缺口：`assertions=0`、`stage_event_count=0`、`ref_replayed_unique=0`，`mysql_commit_final_clean_state` 混计入 `business_unique`（7 而非 6），未校验 MySQL 事务状态位、未校验 `COM_STMT` 未提交前 PG 文本参数查询、未记录 `0000000a`/`0000000b` 与还原前独立观察连接。
- 基线证据目录：`target/pg20-coexist-pg20_02_mysql_commit-66966_57322_1-1798646290338`

### 补断言后完整双端参考验证与重复复验

- 代码基线：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）
- Cargo 共享槽位：`slot-2`（锁已释放）
- 绝对路径 `CARGO_TARGET_DIR`：`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-2`
- `PG_LIBPQ_LIBRARY`：`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq_version = 180000`）
- 参考环境：本机隔离临时目录 `/tmp/pg20_ref_t02.*` 启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46（测试后已停服并确认临时目录已清除，无 DSN/口令落盘）
- 实际命令：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_mysql_commit -- --exact --nocapture --test-threads=1
  ```
- 退出码：`0`（首次完整双端参考运行与同输入重复复验两次均退出码 `0`）
- Rust 测试数：`1 passed; 0 failed; 0 ignored; 1366 filtered out`（RUN 1 耗时 `1.46s`，RUN 2 耗时 `1.19s`）

### 有效计数、清理与缺口汇总（交大计划 21 消费）

| 指标 | 实测值 | 说明 |
| --- | --- | --- |
| `passed` / `unique` / `raw_case_records` | `9` / `9` / `9` | `duplicate_case_ids = []`（6 业务 + 2 wire describe 探测 + 1 清理状态） |
| 有效唯一业务场景数（`business_unique`） | `6` | `com_query` / `com_stmt` × `default` / `3.0` / `3.2` |
| 本地通过唯一业务数（`local_passed_unique`） | `6` | 全部 6 项本地跨方言断言通过 |
| 已重放双端参考唯一业务数（`reference_replayed_unique`） | `6` | MySQL 8.0.46 双连接 + PG 18.4 观察协议重放全部通过 |
| 非目标 PG 版本双端差分且清理通过数（`non_target_pg_diff_and_cleanup_unique`） | `6` | PG `180004` + MySQL `8.0.46` 且 `cleanup_errors = []` |
| 完整精确参考（PG 18.6 + MySQL 8）且清理通过数（`full_diff_and_cleanup_unique`） | `0` | 本机仅有 PG `180004`，缺失精确 PG `180006` |
| 阶段事件数（`stage_event_count`） | `29` | `events.jsonl` 共 38 行（29 stage + 9 case） |
| 实测断言数（`assertion_count`） | `1519` | 由 `CoexistHarness.check` 真实累计 |
| 失败 / 超时 / 跳过 / 清理错误 | `0` / `0` / `0` / `0` | `failed = false`，`cleanup_errors = []` |
| 停服前资源归零期限与实测 | 期限 `5000ms` / 实测 `0ms` | RUN 1 `resource_counts = [0, 0, 1]`、RUN 2 `[0, 0, 0]`，`running_workers = 0`，`open_contexts = 0`，`active_executing_queries = 0`，`copy_out_active_sessions = 0`，`table/query_guards = 0/0` |
| 停服后资源与双监听释放 | `[0, 0, 0]` / 双监听已关闭 | `pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 删除并查 `information_schema.schemata` 确认消失 |

### 缺口

1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：本机 Homebrew PostgreSQL 18 为 `18.4`（`180004`），已在 MySQL 8.0.46 双连接与 PG 18.4 完成真实双端重放，待提供 PostgreSQL `18.6`（`180006`）参考实例时用同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 6`。
2. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不替代 RealTiKV 持久化验证（范围外）。

### 脱敏原始证据索引

- 首次完整双端参考运行：`target/pg20-coexist-pg20_02_mysql_commit-69011_57714_1-1798646553283/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 同输入重复复验运行：`target/pg20-coexist-pg20_02_mysql_commit-69110_57763_1-1798646556227/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，验证重复执行自动分配新目录与独立库且清理错误为 `0`）
