# 任务 3：PG 回滚对 MySQL 不可见（`pg20_coexist_pg_rollback`）

验证状态：已完成本地与 PG 18.4 / MySQL 8.0.46 参考差分及清理验收（保留 PG 18.6 精确版本缺口，绝不降级伪报）

## 测试入口与产物

- Rust 集成测试入口：`pkg/server/pg_client_integration_test.rs::pg20_coexist_pg_rollback`（Rust `task_id = "pg20_03_pg_rollback"`）
- 公共 Rust 探针：`pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe`
- 共享双入口夹具：`pkg/server/testdata/pg20_coexist_common.py`
- Python 协议采集脚本：`pkg/server/testdata/pg20_coexist_03_pg_rollback.py`
- 计划来源：`.plans/2026-12-30-postgresql18-双方言验收补证/plan.md` 与 `3-PG回滚对MySQL不可见.md`
- 聚焦验证命令（领取 Cargo 共享槽位后执行）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_pg_rollback -- --exact --nocapture --test-threads=1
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

1. **PG Wire Describe 探测（`pg_rollback_wire_describe_{3.0,3.2}`，`category="probe"`）**
   - `Parse` + `Describe('S')`：`UPDATE public.t SET v = $1::int4 WHERE id = $2::int4` 返回 `ParameterDescription = [23, 23]` 与 `NoData`；`SELECT v FROM public.t WHERE id = $1::int4` 返回 `ParameterDescription = [23]` 与 `RowDescription(name="v", oid=23, size=4)`。
2. **Simple Q 回滚路径（`pg_rollback_simple_{default,3.0,3.2}`，`category="business"`）**
   - 阶段：`init_and_mapping` → `begin_and_update` → `uncommitted_observe` → `rollback_and_post_rollback_observe` → `independent_observer_and_restore`。
   - 初态核验：A 读 `public.t` 为 `[(1, 10)]`，M 读 `D.t` 为 `[(1, 10)]`、`E.t` 为 `[(1, 90)]`。
   - A 执行 `BEGIN`（`T`）并 `UPDATE public.t SET v = 12 WHERE id = 1`（`PGRES_COMMAND_OK`、`UPDATE 1`、`cmd_tuples = "1"`）。
   - 事务内：A 经 Simple 读 `12`、二进制 `PQexecParams` 读 `0000000c`、有序行 `[(1, 12)]`；M 经 `COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE` 及有序行均读 `10`。
   - `ROLLBACK`（`PGRES_COMMAND_OK`、`ROLLBACK`、`I`）后：A 读 `10`（二进制 `0000000a`、有序行 `[(1, 10)]`），M 经 `COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE` 及有序行均读 `10`，哨兵 `E.t = [(1, 90)]`。
   - 重置前新建独立 PG / MySQL 观察连接验证回滚原值 `[(1, 10)]` / `COUNT(*) = 1` / `E.t = [(1, 90)]` / `tx_status = I`，随后还原并再次通过独立连接复核。
3. **Extended Prepared 回滚路径（`pg_rollback_extended_prepared_{default,3.0,3.2}`，`category="business"`）**
   - `PQprepare` + `PQdescribePrepared`：`UPDATE public.t SET v = $1::int4 WHERE id = $2::int4`（`param_types=[23, 23]`）与 `SELECT v FROM public.t WHERE id = $1::int4`（`param_types=[23]`）。
   - `BEGIN` 后 `PQexecPrepared` 绑定 `("12", "1")` 写入（`UPDATE 1`、`cmd_tuples = "1"`）；A 文本 `"12"` 与二进制 `0000000c` 回读一致且与 `PQdescribePrepared` 的 `name/oid/size/mod/table/attribute` 一致；M 普通与预处理均读 `10`。
   - `ROLLBACK` 后：A 文本 `"10"`、二进制 `0000000a` 及有序行均恢复 `10`，M 普通与预处理均读 `10`，哨兵 `E.t = [(1, 90)]`；先经独立连接验证原值再还原复核。
4. **Extended `PQexecParams` 二进制回滚路径（`pg_rollback_extended_binary_{default,3.0,3.2}`，`category="business"`）**
   - `BEGIN` 后以显式 `[23, 23]` 二进制参数 `[!i(12), !i(1)]` 执行 `UPDATE`（`UPDATE 1`、`cmd_tuples = "1"`）；A 二进制 `0000000c` 与文本 `"12"` 均读 `12`，M 普通与预处理均读 `10`。
   - `ROLLBACK` 后：A 二进制 `0000000a` 与文本 `"10"` 均读 `10`，M 普通与预处理均读 `10`，哨兵 `E.t = [(1, 90)]`；先经独立连接验证原值再还原复核。
5. **DROP 前独立连接残留校验（`pg_rollback_independent_verify`，`category="cleanup"`）**
   - 在任何夹具删除前开启全新独立 PG 与 MySQL 连接，配置 READ COMMITTED，核验 `public.t` 与 `D.t` 为 `[(1, 10)]`、`COUNT(*) = 1`、MySQL 预处理读 `10`、`E.t = [(1, 90)]` 且 `pg_tx_status = I`，并调用 `mark_cleanup_verified` 标记全部 9 个业务用例清理已核验。
6. **参考端真实重放与差分**
   - PostgreSQL 18.4（`server_version_num = 180004`，隔离临时实例）：双独立连接（writer A + observer B）在专用表上重放 Simple、`PQprepare`/`PQdescribePrepared`/`PQexecPrepared` 与二进制 `PQexecParams` 回滚，核对命令标签（`UPDATE 1`/`ROLLBACK`）、`cmd_tuples="1"`、事务内 `0000000c`、回滚后 `0000000a`、可见性隔离与 `oid=23/size=4/mod=-1/attribute=2`；仅实例分配的 `table` OID 不同（local `1073742146` vs ref `16388`），属正常对象 ID 差异。因参考版本为 `180004` 而非目标 `180006`，记为 `non_target_version_replayed`，不计入 `full_diff_and_cleanup_unique`。
   - MySQL 8.0.46（隔离临时实例）：双独立连接在专用库表上重放事务回滚可见性与 `COM_QUERY` / `COM_STMT_PREPARE/EXECUTE` 读取，`type_code=0x03`、`charset=63`、`decimals=0`、`length`、`flags`、`warnings=0` 与值完全一致（`com_query_metadata_deltas = {}`，`com_stmt_metadata_deltas = {}`）。

## 运行期实测证据（2026-12-30）

### 首次基线观测（补断言前）

- 槽位：`slot-1`（`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`）
- 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（`3.18s`）
- 发现：`local_passed_unique = 10`（将 `pg_rollback_independent_verify` 误计入 `business`）、`assertion_count = 0`（原脚本使用裸 `assert` 未通过 `h.check` 计数）、`stage_event_count = 0`、`ref_replayed_unique = 0`（仅打开参考连接未做真实回滚重放）、Extended 路径缺少 MySQL `COM_STMT` 观察与重置前独立观察连接核验。
- 基线证据目录：`target/pg20-coexist-pg20_03_pg_rollback-74786_56329_1-1798645351863/`

### 补断言与双参考复验执行记录

- 代码基线：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）
- Cargo 共享槽位：`slot-4`（`slot-1..3` 由同批次并行任务占用）
- 绝对路径 `CARGO_TARGET_DIR`：`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-4`
- `PG_LIBPQ_LIBRARY`：`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq_version = 180000`）
- 参考环境：本机隔离临时目录 `/tmp/pg20_ref_t03.XXXXXX` 启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46（测试退出由 `trap` 停服并删除临时目录，已核验无残留及无敏感字段落盘）
- 实际命令（连续执行两轮）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_pg_rollback -- --exact --nocapture --test-threads=1
  ```
- 退出码：`0`（Run 1 与同输入重复复验 Run 2 均退出码 `0`）
- Rust 测试数：`1 passed; 0 failed; 0 ignored; 1366 filtered out`（Run 1 耗时 `1.57s`；Run 2 耗时 `1.32s`）

### 有效计数、清理与缺口汇总（交大计划 21 消费）

| 指标 | Run 1 实测值 | Run 2（复验）实测值 | 说明 |
| --- | --- | --- | --- |
| `passed` / `unique` / `raw_case_records` | `12` / `12` / `12` | `12` / `12` / `12` | `duplicate_case_ids = []`（9 业务 + 2 wire describe 探测 + 1 清理校验） |
| 有效唯一业务场景数（`business_unique`） | `9` | `9` | `simple` / `extended_prepared` / `extended_binary` × `default` / `3.0` / `3.2` |
| 本地通过唯一业务数（`local_passed_unique`） | `9` | `9` | 全部 9 项本地跨方言断言通过 |
| 已重放双端参考唯一业务数（`reference_replayed_unique`） | `9` | `9` | PG 18.4 双连接 + MySQL 8.0.46 双连接重放全部通过 |
| 非目标 PG 版本完整差分与清理数（`non_target_pg_diff_and_cleanup_unique`） | `9` | `9` | PG 18.4 + MySQL 8.0.46 差分及清理全通过 |
| 完整精确参考（PG 18.6 + MySQL 8）且清理通过数（`full_diff_and_cleanup_unique`） | `0` | `0` | 本机仅有 PG `180004`，缺失精确 PG `180006` |
| 阶段事件数（`stage_event_count`） | `41` | `41` | `events.jsonl` 共 53 行（41 stage + 12 case） |
| 实测断言数（`assertion_count`） | `1540` | `1540` | 由 `CoexistHarness.check` 真实累计 |
| 失败 / 超时 / 跳过 / 清理错误 | `0` / `0` / `0` / `0` | `0` / `0` / `0` / `0` | `failed = false`，`cleanup_errors = []` |
| 停服前资源归零期限与实测 | 期限 `5000ms` / 实测 `0ms` | 期限 `5000ms` / 实测 `0ms` | `resource_counts = [0,0,1]` / `[0,0,0]`，`copy_out_active_sessions = 0`，`table/query_guards = 0/0` |
| 停服后资源与双监听释放 | `[0, 0, 0]` / 双监听已关闭 | `[0, 0, 0]` / 双监听已关闭 | `pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 删除并查 `information_schema.schemata` 确认消失 |

### 缺口

1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：本机 Homebrew PostgreSQL 18 为 `18.4`（`180004`），已在 PG 18.4 与 MySQL 8.0.46 完成真实双端重放，待提供 PostgreSQL `18.6`（`180006`）参考实例时用同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 9`。
2. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不替代 RealTiKV 持久化验证（范围外）。

### 脱敏原始证据索引

- 补断言前首次基线运行：`target/pg20-coexist-pg20_03_pg_rollback-74786_56329_1-1798645351863/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 首次完整双端参考运行（Run 1）：`target/pg20-coexist-pg20_03_pg_rollback-67101_57351_1-1798646317683/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 同输入重复复验运行（Run 2）：`target/pg20-coexist-pg20_03_pg_rollback-67188_57405_1-1798646320663/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，验证重复执行自动分配新目录与独立库且清理错误为 `0`）
