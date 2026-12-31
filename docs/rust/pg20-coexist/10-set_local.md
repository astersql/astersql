# 任务 10：事务局部设置回退（`pg20_coexist_set_local`）

验证状态：已完成本地与 PG 18.4 / MySQL 8.0.46 参考差分及清理验收（保留 PG 18.6 精确版本缺口，绝不降级伪报）

## 基本信息与测试入口

- **任务编号**：任务 10（批次 2）
- **来源任务**：`.plans/2026-12-30-postgresql18-双方言验收补证/plan.md` 与原大计划 20（`.plans/2026-10-24-postgresql18-后续整体实施/20-双方言共存与共享行为验收.md` 路线图第 8 章“同进程交替连接”）
- **基线源码 SHA**：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`；首批历史基线 `c84583fd558f6232fb400e19cfeb18aa0fe99a5c` 仅作回溯）
- **目标存储模式**：默认 `CreateAnalyzeSession` 测试存储（RealTiKV 实存储不在本轮范围）
- **Rust 集成测试入口**：`pkg/server/pg_client_integration_test.rs::pg20_coexist_set_local`（Rust `task_id = "pg20_10_set_local"`）
- **公共 Rust 探针**：`pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe`
- **共享双入口夹具**：`pkg/server/testdata/pg20_coexist_common.py`
- **Python 双入口验收脚本**：`pkg/server/testdata/pg20_coexist_10_set_local.py`
- **聚焦验证命令（领取 Cargo 共享槽位后执行）**：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_set_local -- --exact --nocapture --test-threads=1
  ```

## 冻结输入

- **同进程双 listener 与三连接拓扑**：
  - PG 连接 `A`（主事务连接，`dbname=D`，初态 `search_path = public`）。
  - PG 连接 `B`（同方言旁观物理连接，`dbname=D`，`backend_pid` 独立于 `A`，初态 `search_path = public`）。
  - MySQL 连接 `M`（同进程跨方言连接，`database=D`，记录初始 `@@sql_mode` 与可区分行为查询 `SELECT CHAR_LENGTH('a\nb') AS esc_len`）。
  - 运行期记录 `server_pid`、`pg_port`、`mysql_port`、`pg_a/b_backend_pid`、`mysql_connection_id`、`git_sha`、`git_dirty`、角色、编码、时区、`search_path`、`sql_mode`、协议与实际隔离级别。
- **唯一业务对象与哨兵**：
  - 唯一库 `D`：`D.t (id INT PRIMARY KEY, v INT)` 初态 `[(1, 10)]`。
  - 哨兵库 `E`：`E.t (id INT PRIMARY KEY, v INT)` 初态 `[(1, 90)]`。
  - 映射与双向读写核验：核对 `A`/`B` 的 `current_database()`、`current_schema()`（`public`）、`information_schema.tables`、`RowDescription` 的 `table` OID/`attribute` 与 `ColumnDefinition41` 的 `schema`/`table`/`org_table`；通过 PG `UPDATE public.t SET v = 14 WHERE id = 1` → MySQL 观察 `D.t = [(1, 14)]` 且 `E.t = [(1, 90)]`，再由 MySQL `UPDATE D.t SET v = 10 WHERE id = 1` → PG `A`/`B` 观察 `public.t = [(1, 10)]` 且 `E.t = [(1, 90)]`，确证 `public.t == D.t` 且哨兵 `E.t` 严格隔离。
- **隔离级别与连接约束**：
  - `A`、`B` 均配置并回读 `READ COMMITTED`（`read committed`），初始事务状态为 `I`。
  - `M` 配置并回读 `READ COMMITTED`（`READ-COMMITTED`）且 `autocommit = 1`。
- **协议覆盖矩阵**：
  - PG `libpq` 18.0（`libpq_version = 180000`）：覆盖 `default`、`3.0`、`3.2`；`SET LOCAL search_path TO pg_catalog, public` 同时覆盖 Simple Query 与 Extended (`PQexecParams`)；每阶段同时覆盖 `SHOW search_path`、`SELECT current_setting('search_path')`、`SELECT current_schema()`（可区分实际行为查询：`public` ↔ `pg_catalog`）、未限定 `SELECT v FROM t WHERE id = 1`（Simple、`PQexecParams` 文本与二进制 `OID_INT4 = 23`）及复用命名 prepared statements（`PQprepare`/`PQdescribePrepared`/`PQexecPrepared` 文本与二进制），严格核对 7 项 `RowDescription` 元数据与非零 `table` OID / `attribute = 2`。
  - Raw PG Wire（`RawPgWire`）：`PROTOCOL_VERSION_30`（3.0）与 `PROTOCOL_VERSION_32`（3.2）覆盖 `Parse`/`Describe('S')` 探测（记为 `category="probe"`，不计入有效业务数）以及空闲态 `SET LOCAL` 的 Simple (`Q`) + Extended (`Parse`/`Bind`/`Execute`/`Close`/`Sync`) 双路径 `NoticeResponse` WARNING `25P01` 验证。
  - MySQL `M`：每阶段同时覆盖 `SELECT @@sql_mode`、`SELECT CHAR_LENGTH('a\nb') AS esc_len`（可区分 `NO_BACKSLASH_ESCAPES` 行为查询：`3` ↔ `4`，零警告）、`COM_QUERY` 与 `COM_STMT_PREPARE`/`COM_STMT_EXECUTE`（`MYSQL_TYPE_LONG = 0x03`）读 `D.t`，以及有序 `SELECT id, v FROM D.t ORDER BY id` 与 `E.t ORDER BY id`，严格核对 11 项 `ColumnDefinition41` 元数据。

## 逐方言预期值、元数据与阶段断言

1. **PG Wire Describe 探测（`t10_wire_describe_{3.0,3.2}`，`category="probe"`）**
   - `SELECT current_setting('search_path')`：`ParameterDescription = []`，`RowDescription(oid=25, size=-1)`。
   - `SELECT current_schema()`：`ParameterDescription = []`，`RowDescription(oid=19, size=64)`。
   - `SELECT v FROM t WHERE id = $1::int4`：`ParameterDescription = [23]`，`RowDescription(name="v", oid=23, size=4, mod=-1, table>0, attribute=2)`。
2. **COMMIT 与 ROLLBACK 回退路径（A→M→A 交替 + B 隔离，`t10_set_local_{commit,rollback}_{simple,extended}_{default,3.0,3.2}`，`category="business"`，共 12 项）**
   - 阶段：`before_tx` → `in_tx_a_to_m_to_a_and_b_isolated` → `after_{commit,rollback}_reverted`。
   - 事务内：`A` 执行 `BEGIN` 与 Simple/Extended `SET LOCAL search_path TO pg_catalog, public`（返回 `PGRES_COMMAND_OK` / `SET`）→ `A` 观测 `tx_status == 'T'`、`SHOW search_path == "pg_catalog, public"`、`current_setting('search_path') == "pg_catalog, public"`、`current_schema() == "pg_catalog"`、`t.v == 10`（含二进制 `0000000a` 及稳定 `table` OID）→ `M` 观测 `@@sql_mode` 与 `CHAR_LENGTH('a\nb') == "3"`、`D.t == 10`、`E.t == 90` 不变 → `A` 再次复核（A→M→A）保持 `pg_catalog, public` / `pg_catalog` / `'T'` → `B` 观测仍为 `public` / `current_schema() == "public"` / `'I'` / `t.v == 10`。
   - 事务后：`A` 执行 `COMMIT` 或 `ROLLBACK` → `A` 精确回退至 `tx_status == 'I'`、`SHOW search_path == "public"`、`current_setting('search_path') == "public"`、`current_schema() == "public"`，`B` 与 `M` 全程不变。
3. **M→A→M 交替穿插（`t10_interleave_m_to_a_to_m_{default,3.0,3.2}`，`category="business"`，共 3 项）**
   - 阶段：`m_mutated_then_a_b_isolated_then_m` → `a_set_local_and_commit_under_toggled_m` → `m_restored_and_a_verified`。
   - 仅 `M` 切换 `@@sql_mode` 加入 `NO_BACKSLASH_ESCAPES` → `M` 的 `CHAR_LENGTH('a\nb')` 从 `"3"` 变为 `"4"`（零警告），`A`/`B` 均保持 `search_path = "public"` 与 `current_schema() = "public"`，`M` 复核仍为切换态（M→A→M）。
   - 在 `M` 保持切换态下，仅 `A` 执行 `BEGIN` + `SET LOCAL search_path TO pg_catalog, public` 并 `COMMIT`：`A` 事务内生效且提交后回退，`B` 保持 `public`，`M` 始终保持 `NO_BACKSLASH_ESCAPES` 与 `"4"`。
   - 最后仅 `M` 恢复基线 `@@sql_mode`，`M` 回到 `"3"` 且 `A`/`B` 保持 `public`。
4. **事务外（空闲态 `I`）`SET LOCAL` 变体（`t10_outside_tx_libpq_{default,3.0,3.2}` 3 项 + `t10_outside_tx_wire_notice_{3.0,3.2}` 2 项，`category="business"`，共 5 项）**
   - libpq（`default`/`3.0`/`3.2`）：空闲态依次执行 Simple 与 Extended `PQexecParams` `SET LOCAL search_path TO pg_catalog, public`，均返回 `PGRES_COMMAND_OK` / `SET`，`tx_status == 'I'`，`SHOW search_path`、`current_setting('search_path')` 与 `current_schema()` 均保持 `"public"`（无持久修改），`B`/`M` 不变。
   - Raw PG Wire（`3.0` 与 `3.2`）：空闲态依次通过 Simple (`Q`) 与 Extended (`Parse`/`Bind`/`Execute`/`Close`/`Sync`) 发送 `SET LOCAL search_path TO pg_catalog, public`，两条路径均观测到 `NoticeResponse ('N')`（`S == "WARNING"`, `V == "WARNING"`, `C == "25P01"`, `M == "SET LOCAL can only be used in transaction blocks"`）、`CommandComplete ('C') == "SET"`、`ReadyForQuery ('Z') == 'I'`，且后续 `SHOW search_path` 与 `SELECT current_schema()` 均保持 `"public"`，`B`/`M` 不变。
5. **参考端真实重放与差分**
   - **PostgreSQL 18.4（`server_version_num = 180004`，隔离临时实例）**：专用表 + 独立双连接（A/B）+ Raw PG Wire（3.0 & 3.2）完整重放 COMMIT/ROLLBACK（Simple & Extended）、跨连接 B 隔离以及空闲态 Simple & Extended `NoticeResponse` WARNING `25P01`。全部值、命令标签、事务状态、7 项 `RowDescription` 字段（`expr_col_name_deltas = []`）以及 3.0/3.2 Simple & Extended 诊断消息（`notice_message_deltas = {}`）均**零差异完全一致**。因参考版本为 `180004` 而非目标 `180006`，记为 `non_target_version_replayed`，不计入 `full_diff_and_cleanup_unique`。
   - **MySQL 8.0.46（隔离临时实例）**：专用库重放 `@@sql_mode` 切换 `NO_BACKSLASH_ESCAPES` + `SELECT CHAR_LENGTH('a\nb') AS esc_len`（`"3"` ↔ `"4"`，零警告）+ `COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE` 读取 `t`；全部 11 项 `ColumnDefinition41` 元数据完全一致（`metadata_deltas = {}`）。

## 运行期实测证据（2026-12-30）

### 首次现状基线观测（补断言前）

- 沙盒内运行触发本地 `127.0.0.1` 连接权限拦截（`PermissionError: [Errno 1] Operation not permitted`），随后仅对测试命令使用沙盒外运行；原脚本首次观测通过 `1 passed`（证据目录 `target/pg20-coexist-pg20_10_set_local-75314_58751_1-1798647264938`），但暴露了以下缺口：`task_id` 漂移（`pg20_coexist_10_set_local` vs Rust `pg20_10_set_local`）、`assertion_count = 0`、`stage_event_count = 0`、无双向读写映射证明、无 `current_schema()` 可区分行为校验与 `table` OID/二进制参数化/复用 prepared 断言、无 M→A→M 交替与 MySQL `sql_mode` 可区分行为校验、无空闲态 Extended 原始帧 `25P01` 校验、参考探测未接入双端差分且误计入业务数、无失败前值快照与独立连接终态核查。
- 实测中发现一项行为约束：AsterSQL 的 `SessionQuery::CurrentSetting` 仅拦截单列 `SELECT current_setting('search_path')`（多列 `SELECT current_setting('search_path'), current_schema()` 会落入 SQL 函数求值并报 `42883: function current_setting(text) does not exist`），脚本据此分别预处理/查询 `SELECT current_setting('search_path')` 与 `SELECT current_schema()`（单列），不改动共享 Rust 生产文件。

### 补齐断言后验证执行记录（首次完整双端参考 + 同输入重复复验）

- **代码基线**：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）
- **Cargo 共享槽位**：`slot-1`
- **绝对路径 `CARGO_TARGET_DIR`**：`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`
- **`PG_LIBPQ_LIBRARY`**：`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq_version = 180000`）
- **参考环境**：本机 `/tmp/pg20_ref_t10.XXXXXX` 隔离临时目录启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46，退出 `trap` 自动停服并删除临时目录，无 DSN 或口令打印/落盘
- **实际命令**：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_set_local -- --exact --nocapture --test-threads=1
  ```
- **退出码**：首次完整运行 `0`（耗时 `2.15s`）；同输入重复复验 `0`（耗时 `2.12s`）
- **Rust 测试数**：`1 passed; 0 failed; 0 ignored; 1366 filtered out`

### 有效计数、清理与缺口汇总（交大计划 21 消费）

| 指标 | 首次完整运行 | 同输入重复复验 | 说明 |
| --- | --- | --- | --- |
| `passed` / `unique` / `raw_case_records` | `23` / `23` / `23` | `23` / `23` / `23` | `duplicate_case_ids = []`（20 业务 + 2 wire describe 探测 + 1 清理状态） |
| 有效唯一业务场景数（`business_unique`） | `20` | `20` | `(commit/rollback × simple/extended + m_to_a_to_m + outside_tx_libpq) × 3` + `wire_notice × 2` |
| 本地通过唯一业务数（`local_passed_unique`） | `20` | `20` | 全部 20 项本地跨方言断言通过 |
| 已重放双端参考唯一业务数（`reference_replayed_unique`） | `20` | `20` | PG 18.4（双连接 + 3.0/3.2 raw wire）+ MySQL 8.0.46 真实重放全部通过 |
| 非目标 PG 版本参考且清理通过数（`non_target_pg_diff_and_cleanup_unique`） | `20` | `20` | PG 18.4 + MySQL 8.0.46 零差异差分与清理全部通过 |
| 完整精确参考（PG 18.6 + MySQL 8）且清理通过数（`full_diff_and_cleanup_unique`） | `0` | `0` | 本机仅有 PG `180004`，缺失精确 PG `180006` |
| 阶段事件数（`stage_event_count`） | `58` | `58` | `events.jsonl` 共 81 行（58 stage + 23 case），脱敏核查通过 |
| 实测断言数（`assertion_count`） | `18621` | `18621` | 由 `CoexistHarness.check` 真实累计 |
| 失败 / 超时 / 跳过 / 清理错误 | `0` / `0` / `0` / `0` | `0` / `0` / `0` / `0` | `failed = false`，`cleanup_errors = []` |
| 停服前资源归零期限与实测 | 期限 `5000ms` / 实测 `0ms` | 期限 `5000ms` / 实测 `0ms` | `resource_counts = [0, 0, 0]`，`copy_out_active_sessions = 0`，`table/query_guards = 0/0` |
| 停服后资源与双监听释放 | `[0, 0, 0]` / 双监听已关闭 | `[0, 0, 0]` / 双监听已关闭 | `pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 删除并查 `information_schema.schemata` 确认消失 |

### 缺口与说明

1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：本机 Homebrew PostgreSQL 18 为 `18.4`（`180004`），已在 PG 18.4 与 MySQL 8.0.46 完成真实双端重放且零差异；提供 PostgreSQL `18.6`（`180006`）参考实例后以同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 20`。
2. 观察到范围外函数求值约束：多列 `SELECT current_setting('search_path'), current_schema()` 未被 `SessionQuery::CurrentSetting` 拦截，会报 `42883: function current_setting(text) does not exist`（单列 `SELECT current_setting('search_path')` 与 `SELECT current_schema()` 均完全正常，且属于本任务范围外通用 SQL 函数注册事项，未改动共享 Rust 文件）。
3. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不替代 RealTiKV 持久化验证（范围外）。

### 脱敏原始证据索引

- 补断言前现状基线观测：`target/pg20-coexist-pg20_10_set_local-75314_58751_1-1798647264938/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 首次完整双端参考运行：`target/pg20-coexist-pg20_10_set_local-80311_59418_1-1798647709422/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 同输入重复复验运行：`target/pg20-coexist-pg20_10_set_local-80878_59481_1-1798647748646/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，验证每次重跑自动分配新目录与独立库且清理错误为 `0`）
