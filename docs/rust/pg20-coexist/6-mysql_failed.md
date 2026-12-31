# 任务 6：MySQL 错误事务不污染 PG（`pg20_coexist_mysql_failed`）

验证状态：已完成本地与 MySQL 8.0.46 / PG 18.4 参考差分及清理验收（保留 PG 18.6 精确版本缺口，绝不降级伪报）

## 测试入口与产物

- Rust 集成测试入口：`pkg/server/pg_client_integration_test.rs::pg20_coexist_mysql_failed`（Rust `task_id = "pg20_06_mysql_failed"`）
- 公共 Rust 探针：`pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe`
- 共享双入口夹具：`pkg/server/testdata/pg20_coexist_common.py`
- Python 协议采集脚本：`pkg/server/testdata/pg20_coexist_06_mysql_failed.py`
- 计划来源：`.plans/2026-12-30-postgresql18-双方言验收补证/plan.md` 与 `6-MySQL错误事务不污染PG.md`
- 聚焦验证命令（领取 Cargo 共享槽位后执行）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_mysql_failed -- --exact --nocapture --test-threads=1
  ```

## 冻结输入

- 同 Server 双入口实例：MySQL 连接 M（写入与触发冲突者）与 PG 连接 A（`dbname=D`，观察与会话设置者）共享同一 AsterSQL `Server` 与 `Domain`（存储模式：`CreateAnalyzeSession` 测试存储，不冒充 RealTiKV）；运行期采集并记录 `server_pid`、`pg_port`、`mysql_port`、`pg_backend_pid`、`mysql_connection_id`、`git_sha`、`git_dirty`、角色、编码、时区、`search_path`、`sql_mode`、协议与实际隔离级别。
- 唯一对象夹具：
  - 业务库 `D`、哨兵库 `E`，均含表 `t (id INT PRIMARY KEY, v INT)`；清理守卫在首个 `CREATE DATABASE` 之前登记，逐个记录创建对象并在停服后于事务外 `DROP DATABASE IF EXISTS` 且查询 `information_schema.schemata` 确认消失。
  - 初态：`D.t` 为 `[(1, 10)]`，哨兵 `E.t` 为 `[(1, 90)]`。
  - 对象映射核验：PG 连接 A 指定 `dbname=D`，`SELECT current_database(), current_schema(), current_user` 返回 `(D, public, root)`，`SHOW search_path` 记录搜索路径，`information_schema.tables` 验证 `D.t` 与 `E.t`，`public.t` 精确映射至 MySQL `D.t` 且不影响 `E.t`；同时采集并校验 PG `A` 初始 `application_name`（`SHOW`、`current_setting`、`PQparameterStatus` 一致）。
- 隔离级别与事务边界：
  - PG 连接 A：`SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED`，回读 `SHOW transaction_isolation` = `read committed`，每阶段每一步前后均校验事务状态 `I`（绝不进入 `E`）。
  - MySQL 连接 M：`SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED` + `SET autocommit = 1`，回读 `SELECT @@transaction_isolation, @@autocommit` = `('READ-COMMITTED', '1')`。
  - 每一步均在前一响应完成后执行；观察者 A 在空闲态 `I` 发起新的自动提交查询（Simple Q、Extended `PQexecParams` 文本/二进制）及准备语句新 Bind（`PQexecPrepared` 文本/二进制），并逐段执行 `SET application_name` → `SHOW`/`current_setting`/`PQparameterStatus` → `RESET application_name` → 回读初值，按阶段记录 `SELECT id, v FROM <限定表> ORDER BY id` 完整有序行。
- 协议覆盖矩阵：
  - PG 观察端：`h.protocol_modes()`（`default`、`3.0`、`3.2`，libpq 18.0，`libpq_version = 180000`），叠加 Raw wire `Parse`/`Describe` 探测（`3.0`、`3.2`，记为 `category="probe"`，不计入有效业务数）。
  - MySQL 写入端：普通协议 `COM_QUERY` 与预处理协议 `COM_STMT_PREPARE`/`COM_STMT_EXECUTE`（参数化 `UPDATE` 绑定 `MYSQL_TYPE_LONG` `(13, 1)`、参数化重复主键 `INSERT` 绑定 `(1, 99)`、参数化 `SELECT` 绑定 `(1)`）+ `COM_STMT_CLOSE` + `COM_PING`。

## 逐方言预期值、元数据与阶段断言

1. **PG Wire Describe 探测（`t6_pg_wire_describe_{3.0,3.2}`，`category="probe"`）**
   - `Parse` + `Describe('S')`：`SELECT v FROM public.t WHERE id = $1::int4` 返回 `ParameterDescription = [23]` 与 `RowDescription(name="v", oid=23, size=4)`。
2. **MySQL `COM_QUERY` 重复主键错误隔离路径（`t6_com_query_dup_pk_{default,3.0,3.2}`，`category="business"`）**
   - 阶段：`init_and_mapping` → `begin_and_update` → `dup_pk_error_and_pg_unpolluted` → `rollback_and_recovery` → `independent_observer_and_restore`。
   - 写入阶段：M 执行 `BEGIN`（`SERVER_STATUS_IN_TRANS` 置位、`warnings = 0`）与 `UPDATE \`D\`.t SET v = 13 WHERE id = 1`（`affected_rows == 1`、`IN_TRANS` 置位、`warnings = 0`），M 自读 `13` / `[(1, 13)]`；PG A 维持 `I`、全路径读 `10`（二进制 `0000000a`）/ `[(1, 10)]` 并成功完成 `SET`/`SHOW`/`current_setting`/`PQparameterStatus`/`RESET application_name` 恢复初值。
   - 重复主键冲突阶段：M 执行 `INSERT INTO \`D\`.t (id, v) VALUES (1, 99)` 返回本方言错误 `ok = False`、`error_code == 1062`、`sqlstate == "23000"`（硬断言 `sqlstate != "25P02"`、非空消息、`rows == []`、`affected_rows == 0`，无伪成功帧）。冲突后 M 事务仍活跃（`IN_TRANS` 置位），自读与有序行仍保留未提交值 `13` / `[(1, 13)]`（绝不套用 PG 的 `E`/`25P02` 且不丢失应保留的 `13`）；同时 PG A 维持 `I`、全路径读 `10`、再次完成 `SET`/`SHOW`/`current_setting`/`PQparameterStatus`/`RESET application_name` 恢复初值。
   - 回滚恢复阶段：M 显式 `ROLLBACK`（`IN_TRANS` 清零、`warnings = 0`）后，M（`COM_QUERY` + `COM_STMT` + 有序行 + `COM_PING`）与 PG A（Simple + Extended 文本/二进制 + 有序行 + `application_name` 读写恢复）均读 `10` / `[(1, 10)]`，哨兵 `E.t = [(1, 90)]`。
   - 独立观察与还原：新建独立 PG / MySQL 观察连接先核回滚结果 `D.t = [(1, 10)]`、`E.t = [(1, 90)]`，再显式还原 `D.t = 10`、`E.t = 90` 并复核。
3. **MySQL `COM_STMT_PREPARE` / `COM_STMT_EXECUTE` 重复主键错误隔离路径（`t6_com_stmt_dup_pk_{default,3.0,3.2}`，`category="business"`）**
   - 阶段：`init_and_prepare` → `begin_and_update` → `dup_pk_error_and_pg_unpolluted` → `rollback_and_recovery` → `independent_observer_and_restore`。
   - M 预处理 `UPDATE`（2 参数）、`INSERT`（2 参数）与 `SELECT`（1 参数 1 列），记录 `stmt_id`、`param_defs`、`column_defs` 与 `warnings = 0`。
   - `BEGIN` 后执行准备 `UPDATE (13, 1)`，验证 M 经准备 `SELECT` 与 `COM_QUERY` 均读 `13`（`IN_TRANS` 置位），PG A 维持 `I`、读 `10` 并完成 `application_name` 设置与恢复。
   - 执行准备 `INSERT (1, 99)`，硬断言 `error_code == 1062`、`sqlstate == "23000"`、`sqlstate != "25P02"`、无伪成功帧；冲突后**同一准备 `SELECT`** 与 `COM_QUERY` 仍读未提交 `13`（`IN_TRANS` 置位）；PG A 维持 `I`、全路径读 `10` 并完成 `application_name` 设置与恢复。
   - M 显式 `ROLLBACK`（`IN_TRANS` 清零）后，**同一准备 `SELECT`** 与 `COM_QUERY` 均读 `10`（`IN_TRANS` 清零），PG A 全路径读 `10` 并完成 `application_name` 设置与恢复，`COM_STMT_CLOSE` 关闭 3 个准备语句并 `COM_PING` 验证连接健康，哨兵 `E.t = [(1, 90)]`，随后经独立连接（含独立 MySQL 准备读）先核回滚再还原复核。
4. **最终独立连接清理前核验（`t6_final_clean_state`，`category="cleanup"`）**
   - 开启独立全新 PG 与 MySQL 连接复核 `D.t = [(1, 10)]`、`E.t = [(1, 90)]`（含 PG 二进制与 MySQL 预处理读），标记 6 项业务场景 `cleanup_verified = true`。
5. **参考端真实重放与差分**
   - MySQL 8.0.46（隔离临时实例）：双独立连接（写入连接 + 独立观察连接）重放 `COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE` 的 `BEGIN` → `UPDATE 13` → 重复主键 `INSERT (1, 99)`（`1062`/`23000`）→ 冲突后写入者仍读 `13`（`IN_TRANS=True`）且观察者读 `10`（`IN_TRANS=False`）→ `ROLLBACK`（`IN_TRANS=False`）→ 双方读 `10`（含同一准备 `SELECT` 再执行与 `COM_STMT_CLOSE` + 重连复核）；本地与 MySQL 8.0.46 在错误号、SQLSTATE、冲突后事务内保留 `13`、状态位转换及 `ColumnDefinition41`（`name="v"`, `type_code=0x03`, `charset=63`, `decimals=0`, `length`, `flags`, `warnings=0`）完全一致（`metadata_deltas = {}`）。
   - PostgreSQL 18.4（`server_version_num = 180004`，隔离临时实例）：专用表重放 Simple Q、Extended `PQexecParams`（文本/二进制）、`PQprepare`/`PQdescribePrepared`/新 Bind `PQexecPrepared`（文本/二进制）以及 `SET`/`SHOW`/`current_setting`/`PQparameterStatus`/`RESET application_name` 契约，核对 `command="SELECT 1"`、`cmd_tuples="1"`、`raw_hex="0000000a"`、`SET`/`RESET` 命令标签与 `tx_status="I"`、`name="v"/oid=23/size=4/mod=-1/attribute=2`；仅实例分配的 `table` OID 不同（local `1073742146` vs ref `16384`），属正常对象 ID 差异。因参考版本为 `180004` 而非目标 `180006`，记为 `non_target_version_replayed`，不计入 `full_diff_and_cleanup_unique`。

## 运行期实测证据（2026-12-30）

### 首次现状观测（补齐断言前）

- 补齐断言前运行同一过滤命令（槽位 `slot-1`，无参考实例、原脚本使用原生 `assert`）：退出码 `0`，1 个 Rust 测试通过（`1.01s`），但 `task_id = "pg20_coexist_06_mysql_failed"` 与 `rust_task_id = "pg20_06_mysql_failed"` 不一致、`assertion_count = 0`、`stage_event_count = 0`、`ref_replayed_unique = 0`、无参考端冲突重放与独立连接终检。证据目录：`target/pg20-coexist-pg20_06_mysql_failed-70057_57952_1-1798646655485/`。

### 补齐断言与双端参考后的验证执行记录

- 代码基线：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）
- 语法检查（沙盒内）：`python3 -B -m py_compile pkg/server/testdata/pg20_coexist_06_mysql_failed.py` 退出码 `0`
- Cargo 共享槽位与绝对路径 `CARGO_TARGET_DIR`：
  - Run 1（首次完整双端参考）：`slot-2`（`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-2`，锁已释放）
  - Run 2（同输入重复复验）：`slot-1`（`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`，锁已释放）
- `PG_LIBPQ_LIBRARY`：`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq_version = 180000`）
- 参考环境：本机隔离临时目录（`/tmp/pg20_ref_t06.XXXXXX`）启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46（测试退出由 `trap` 停服并删除临时目录，核查产物无 DSN/口令等敏感信息）
- 实际命令：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_mysql_failed -- --exact --nocapture --test-threads=1
  ```
- 退出码：Run 1 `0`（`1.31s`），Run 2 `0`（`1.52s`）
- Rust 测试数：两次均为 `1 passed; 0 failed; 0 ignored; 1366 filtered out`

### 有效计数、清理与缺口汇总（交大计划 21 消费）

| 指标 | 实测值（Run 1 & Run 2 一致） | 说明 |
| --- | --- | --- |
| `passed` / `unique` / `raw_case_records` | `9` / `9` / `9` | `duplicate_case_ids = []`（6 业务 + 2 wire describe 探测 + 1 清理状态） |
| 有效唯一业务场景数（`business_unique`） | `6` | `COM_QUERY` / `COM_STMT` × `default` / `3.0` / `3.2` |
| 本地通过唯一业务数（`local_passed_unique`） | `6` | 全部 6 项本地错误事务隔离与恢复断言通过 |
| 已重放双端参考唯一业务数（`reference_replayed_unique`） | `6` | MySQL 8.0.46 双连接冲突重放 + PG 18.4 观察与设置重放全部通过 |
| 非目标 PG 版本完整差分且清理通过数（`non_target_pg_diff_and_cleanup_unique`） | `6` | 含独立连接核验与停服后清理归零 |
| 完整精确参考（PG 18.6 + MySQL 8）且清理通过数（`full_diff_and_cleanup_unique`） | `0` | 本机仅有 PG `180004`，缺失精确 PG `180006` |
| 阶段事件数（`stage_event_count`） | `32` | `events.jsonl` 共 41 行（32 stage + 9 case） |
| 实测断言数（`assertion_count`） | `2642` | 由 `CoexistHarness.check` 真实累计 |
| 失败 / 超时 / 跳过 / 清理错误 | `0` / `0` / `0` / `0` | `failed = false`，`cleanup_errors = []` |
| 停服前资源归零期限与实测 | 期限 `5000ms` / 实测 `0ms` | Run 1 `resource_counts = [0, 0, 1]` / Run 2 `[0, 0, 0]`，`running_workers/open_contexts/active_executing_queries = 0/0/0`，`copy_out_active_sessions = 0`，`table/query_guards = 0/0` |
| 停服后资源与双监听释放 | `[0, 0, 0]` / 双监听已关闭 | `pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 删除并查 `information_schema.schemata` 确认消失 |

### 缺口

1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：本机 Homebrew PostgreSQL 18 为 `18.4`（`180004`），已在 MySQL 8.0.46 与 PG 18.4 完成真实双端重放，待提供 PostgreSQL `18.6`（`180006`）参考实例时用同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 6`。
2. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不替代 RealTiKV 持久化验证（范围外）。

### 脱敏原始证据索引

- 补齐断言前现状观测：`target/pg20-coexist-pg20_06_mysql_failed-70057_57952_1-1798646655485/`
- Run 1（首次完整双端参考）：`target/pg20-coexist-pg20_06_mysql_failed-72757_58287_1-1798646933934/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- Run 2（同输入重复复验）：`target/pg20-coexist-pg20_06_mysql_failed-73433_58381_1-1798646989166/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，验证重复执行自动分配新目录与独立库且清理错误为 `0`）
