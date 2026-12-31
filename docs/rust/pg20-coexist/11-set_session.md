# 任务 11：会话设置提交回滚生命周期（`pg20_coexist_set_session`）

验证状态：已完成本地与 PG 18.4 / MySQL 8.0.46 参考差分及清理验收（保留 PG 18.6 精确版本缺口，绝不降级伪报）

## 测试入口与产物

- Rust 集成测试入口：`pkg/server/pg_client_integration_test.rs::pg20_coexist_set_session`（Rust `task_id = "pg20_11_set_session"`）
- 公共 Rust 探针：`pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe`
- 共享双入口夹具：`pkg/server/testdata/pg20_coexist_common.py`
- Python 协议采集脚本：`pkg/server/testdata/pg20_coexist_11_set_session.py`
- 计划来源：`.plans/2026-12-30-postgresql18-双方言验收补证/plan.md` 与 `11-会话设置提交回滚生命周期.md`
- 聚焦验证命令（领取 Cargo 共享槽位后执行）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_set_session -- --exact --nocapture --test-threads=1
  ```

## 冻结输入

- **同 Server 双入口实例**：同一 AsterSQL `Server` 同时暴露 PostgreSQL 与 MySQL 临时 TCP listener，共享 `Domain`（存储模式：`CreateAnalyzeSession` 测试存储，不冒充 RealTiKV）；运行期采集并记录 `server_pid`、`pg_port`、`mysql_port`、`pg_a`/`pg_b` 独立 `backend_pid`、`mysql_m`/`mysql_m2` 独立 `connection_id`、`git_sha`、`git_dirty`、角色、编码、时区、`search_path`、`sql_mode`、协议与实际隔离级别。
- **唯一对象夹具与双向映射核验**：
  - 业务库 `D`、哨兵库 `E`，均含表 `t (id INT PRIMARY KEY, v INT)`，初态 `D.t = [(1, 10)]`、`E.t = [(1, 90)]`；清理守卫在首个 `CREATE DATABASE` 之前登记。
  - 对象映射核验：PG 连接 `A`、`B` 连接 `dbname=D`，核验 `current_database() == D`、`current_schema() == 'public'`、`current_user == 'root'`，`information_schema.tables` 包含 `(D, t)` 与 `(E, t)`；经 MySQL 更新 `D.t` `10 -> 11` 后 PG `public.t` 立即读到 `11` 且 `E.t` 哨兵保持 `90`，再经 PG 恢复 `11 -> 10` 后 MySQL `D.t` 读回 `10`。
  - 隔离级别与初始状态：PG 为 `read committed` 且初始 `tx_status = I`，MySQL 为 `READ-COMMITTED` 且 `autocommit = 1`。
- **各方言冻结设置与可区分行为查询**：
  - **PostgreSQL (`A` / 隔离对端 `B`)**：
    - 生命周期变量：`SET SESSION search_path TO public` / `pg_catalog, public` / `pg_catalog` 及 `RESET search_path`。
    - 可区分行为探针：
      1. `SHOW search_path`（7 项 `RowDescription` 字段：`name="search_path", oid=25(TEXT), size=-1, mod=-1, format=0, table=0, attribute=0`）；
      2. `SELECT current_schema()`（`public` 下返回 `'public'`，`pg_catalog, public` 与 `pg_catalog` 下返回 `'pg_catalog'`；扩展路径同步覆盖 `PQprepare`/`PQdescribePrepared`/`PQexecPrepared`）；
      3. 未限定表解析 `SELECT id, v FROM t ORDER BY id`（`public` 与 `pg_catalog, public` 下解析至 `public.t` 返回 `[['1', '10']]` 且字段 OID `[23, 23]`；`pg_catalog` 下报 `42P01` 证明名称解析真实切换）。
    - 冻结错误路径：
      1. `SET SESSION search_path TO NULL` → `PGRES_FATAL_ERROR`、`SQLSTATE = 42601`、事务进入 `E`，后续 `SHOW search_path` 报 `25P02`；
      2. `search_path = 'pg_catalog'` 下未限定 `SELECT id, v FROM t ORDER BY id` → `PGRES_FATAL_ERROR`、`SQLSTATE = 42P01`、事务进入 `E`，后续 `SELECT current_schema()` 报 `25P02`。
  - **MySQL (`M` / 隔离对端 `M2`)**：
    - 生命周期变量：`SET SESSION sql_mode = ''` / `'ANSI_QUOTES'` / `'HIGH_NOT_PRECEDENCE'`（不强求套用 PG 的回滚恢复语义，按 MySQL 自身参考验证 `COMMIT` 与 `ROLLBACK` 后均保留）。
    - 可区分行为探针（同时覆盖 `COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE`）：
      - `SELECT "v" FROM \`D\`.t WHERE id = 1`（及 `WHERE id = ?`）：
        - `sql_mode = ''` 或 `'HIGH_NOT_PRECEDENCE'` 下，`"v"` 解析为字符串字面量，返回 `[['v']]`（`ColumnDefinition41.table == ""`）；
        - `sql_mode = 'ANSI_QUOTES'` 下，`"v"` 解析为列标识符 `t.v`，返回 `[['10']]`（`ColumnDefinition41.type_code == 3(LONG), table == "t", name == "v"`）。
    - 冻结错误路径：`SET SESSION sql_mode = 'PG20_NONEXISTENT_SQL_MODE'` → `error_code = 1231`、`sqlstate = "42000"`，无伪成功列/行，原 `sql_mode` 与引号解析行为不变。
- **协议覆盖矩阵（libpq 与原始协议分开记录）**：
  - libpq `h.protocol_modes()`（`default`、`3.0`、`3.2`，libpq 18.0 `libpq_version = 180000`）：每模式分别执行 Simple（`PQexec`）与 Extended（`PQexecParams` + `PQprepare`/`PQdescribePrepared`/`PQexecPrepared`），记为 6 个独立业务场景。
  - PG Raw Wire（`PROTOCOL_VERSION_30`、`PROTOCOL_VERSION_32`）：独立执行 `Parse/Describe/Bind/Execute/Sync` 完整生命周期（`COMMIT`、`ROLLBACK`、`42601 -> Z('E') -> 25P02 -> ROLLBACK`、`RESET`、`Close('S')`），记为 2 个独立业务场景。
  - MySQL Wire：`COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE/CLOSE`（主连接 `M` + 独立隔离连接 `M2`）。

## 逐方言预期值、元数据、错误链与阶段断言

1. **同进程身份与双向映射探测（`t11_same_server_identity_and_mapping`，`category="probe"`，不计入业务数）**
   - 核验 4 条物理连接（`A != B`、`M != M2`）的会话上下文、目录映射、`10 -> 11 -> 10` 双向读写与哨兵 `E.t = [(1, 90)]`。
2. **PG `SET SESSION search_path` libpq 全矩阵生命周期（`t11_pg_set_session_{default,3.0,3.2}_{simple,extended}`，6 项 `category="business"`）**
   - 基线 `public`（`SHOW='public'`, `current_schema='public'`, 未限定 `t=[('1','10')]`）；
   - `BEGIN -> SET SESSION search_path TO pg_catalog, public -> COMMIT`：事务内与提交后均保持 `SHOW='pg_catalog, public'`、`current_schema='pg_catalog'`、未限定 `t=[('1','10')]`；期间 `B` 保持 `public`、`M` 保持 `''` 且 `"v"='v'` 并实查 `D.t/E.t`；
   - `BEGIN -> SET SESSION search_path TO public -> ROLLBACK`：事务内 `current_schema()` 变为 `'public'`，回滚后恢复事务前值 `'pg_catalog, public'` 且 `current_schema()` 恢复 `'pg_catalog'`；
   - `BEGIN -> SET SESSION search_path TO pg_catalog -> ROLLBACK`：回滚恢复 `'pg_catalog, public'`；
   - 失败事务 `42601`（`SET SESSION search_path TO NULL`）→ `tx='E'` → `25P02` → `ROLLBACK` 恢复 `'pg_catalog, public'`（无伪成功帧）；
   - 失败事务 `42P01`（`search_path='pg_catalog'` 下未限定 `SELECT id, v FROM t ORDER BY id`）→ `tx='E'` → `25P02` → `ROLLBACK` 恢复 `'pg_catalog, public'` 且未限定 `t` 再次可读；
   - `RESET search_path` 恢复 `'public'` 与 `current_schema()='public'`。
3. **PG Raw Wire 独立生命周期（`t11_pg_raw_wire_{3.0,3.2}`，2 项 `category="business"`）**
   - 独立验证 v3.0 与 v3.2 原始帧 `RowDescription`、`DataRow`、`ErrorResponse`、`ReadyForQuery('I'/'T'/'E')` 在 `COMMIT`、`ROLLBACK`、`42601 -> 25P02 -> ROLLBACK` 与 `RESET` 中的完整语义，且 MySQL `M` 全程未受污染。
4. **MySQL `SET SESSION sql_mode`（`ANSI_QUOTES` + `HIGH_NOT_PRECEDENCE`）生命周期（`t11_mysql_set_session_sql_mode_lifecycle`，1 项 `category="business"`）**
   - `BEGIN -> SET SESSION sql_mode = 'ANSI_QUOTES' -> COMMIT`：保留 `'ANSI_QUOTES'`，`"v"` 在 `COM_QUERY` 与 `COM_STMT_EXECUTE` 中均解析为列值 `10`；`M2` 保持 `''`/`'v'`，`PG A` 保持 `'pg_catalog, public'`/`'pg_catalog'`；
   - `BEGIN -> SET SESSION sql_mode = '' -> ROLLBACK`：**回滚后仍保留 `''`**，`"v"` 恢复字面量 `'v'`；
   - `BEGIN -> SET SESSION sql_mode = 'ANSI_QUOTES' -> ROLLBACK`：**回滚后仍保留 `'ANSI_QUOTES'`**，`"v"` 保持列值 `10`；
   - `BEGIN -> SET SESSION sql_mode = 'HIGH_NOT_PRECEDENCE' -> ROLLBACK`：回滚后保留 `'HIGH_NOT_PRECEDENCE'`；
   - 非法 `PG20_NONEXISTENT_SQL_MODE` → `1231 / 42000`（无伪成功列/行），原值 `'HIGH_NOT_PRECEDENCE'` 保留，随后恢复 `''` 并实查 `D.t/E.t`。
5. **`A → M → A` 与 `M → A → M` 真实双向交替（`t11_alternation_a_m_a`、`t11_alternation_m_a_m`，2 项 `category="business"`）**
   - 每步仅改动一端（交错执行 `COMMIT`、`ROLLBACK`、非法设置报错 `42601`/`42P01`/`1231`），立即同步检查 `A`、`B`、`M`、`M2` 四条会话的设置与可区分行为查询；失败后先验证原值未破坏，再恢复所有会话初始值。
6. **独立连接清理校验（`t11_independent_cleanup_verify`，`category="cleanup"`，不计入业务数）**
   - 恢复全部会话初值并关闭工作连接后，新建独立 PG 与 MySQL 连接核查：新 PG 会话 `SHOW search_path == 'public'`、`current_schema() == 'public'`、`tx_status == 'I'`，新 MySQL 会话 `@@SESSION.sql_mode == orig_sql_mode`，`public.t`/`D.t == [(1, 10)]`、`E.t == [(1, 90)]`，随后标记全部 11 个业务场景清理已核验。
7. **双参考端真实重放与差分**
   - **PostgreSQL 18.4（`server_version_num = 180004`，隔离临时实例）**：双独立连接 + `public` 下唯一临时探针表重放 `COMMIT`、`ROLLBACK`、`42601 -> 25P02 -> ROLLBACK`、`42P01 -> ROLLBACK`、`RESET` 及对端连接 `pg_ref_b` 隔离，清理并核验临时表消失。本地与 PG 18.4 在全部值、`SHOW search_path` 7 项列元数据、`current_schema()` 7 项列元数据（`current_schema_field_deltas = {}`）及 `42601`/`25P02`/`42P01` SQLSTATE 上**完全一致**。因参考版本为 `180004` 而非目标 `180006`，记为 `non_target_version_replayed`，`full_diff_and_cleanup_unique = 0`。
   - **MySQL 8.0.46（隔离临时实例）**：双独立连接 + 专用临时库 `pg20_ref_t11_*` 重放 `''` / `'ANSI_QUOTES'` / `'HIGH_NOT_PRECEDENCE'` 在 `COMMIT` 与 `ROLLBACK` 下的保留行为、`COM_QUERY` 与 `COM_STMT_EXECUTE` 的 `"v"` 引号解析、非法 `1231 / 42000` 与对端连接 `my_ref_b` 隔离，清理并核验临时库消失。本地与 MySQL 8.0.46 在全部值、错误码、SQLSTATE 与 `ANSI_QUOTES` 列元数据上**完全一致**（`ansi_quotes_col_deltas = {}`）。

## 运行期实测证据（2026-12-30）

### 首次基线观测（补断言前）

- 槽位：`slot-2`（`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-2`）
- 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（`1.09s`）
- 发现：`task_id = "pg20_coexist_set_session"` 与 `rust_task_id = "pg20_11_set_session"` 不一致；无 `h.check` 计数（`assertion_count = 0`）、无 `record_stage` 阶段事件（`stage_event_count = 0`）；未区分 `probe`/`cleanup` 与有效业务数；未测 `current_schema()` 与未限定表 `t` 解析（`42P01`）；未测 MySQL `ANSI_QUOTES` 的实际双引号解析与 `ROLLBACK` 保留 `ANSI_QUOTES`；无真正的 `A → M → A` 与 `M → A → M` 单步交替；无双参考端重放与差分（`ref_replayed_unique = 0`，`gaps = 2`）。
- 基线证据目录：`target/pg20-coexist-pg20_11_set_session-79941_59349_1-1798647653610/`

### 补断言与双参考复验执行记录

- 代码基线：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）
- Cargo 共享槽位：`slot-1`
- 绝对路径 `CARGO_TARGET_DIR`：`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`
- `PG_LIBPQ_LIBRARY`：`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq_version = 180000`）
- 参考环境：本机隔离临时目录 `/tmp/pg20_ref_t11.XXXXXX` 启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46（测试退出由 `trap` 停服并删除临时目录，已核验无临时目录残留及无 DSN/口令/取消密钥等敏感字段落盘）
- 实际命令（同输入连续执行两轮）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_set_session -- --exact --nocapture --test-threads=1
  ```
- 退出码：`0`（Run 1 与同输入重复复验 Run 2 均退出码 `0`）
- Rust 测试数：`1 passed; 0 failed; 0 ignored; 1366 filtered out`（Run 1 耗时 `1.45s`；Run 2 耗时 `1.29s`）

### 有效计数、清理与缺口汇总（交大计划 21 消费）

| 指标 | Run 1 实测值 | Run 2（复验）实测值 | 说明 |
| --- | --- | --- | --- |
| `passed` / `unique` / `raw_case_records` | `13` / `13` / `13` | `13` / `13` / `13` | `duplicate_case_ids = []`（11 业务 + 1 身份映射探测 + 1 独立清理校验） |
| 有效唯一业务场景数（`business_unique`） | `11` | `11` | 6 libpq PG + 2 RawPgWire PG + 1 MySQL `sql_mode` + 1 `A→M→A` + 1 `M→A→M` |
| 本地通过唯一业务数（`local_passed_unique`） | `11` | `11` | 全部 11 项本地跨方言断言通过 |
| 已重放双端参考唯一业务数（`reference_replayed_unique`） | `11` | `11` | PG 18.4 双连接 + MySQL 8.0.46 双连接重放与差分全部通过 |
| 非目标 PG 版本完整差分与清理数（`non_target_pg_diff_and_cleanup_unique`） | `11` | `11` | PG 18.4 + MySQL 8.0.46 差分（零元数据偏差）及清理全通过 |
| 完整精确参考（PG 18.6 + MySQL 8）且清理通过数（`full_diff_and_cleanup_unique`） | `0` | `0` | 本机仅有 PG `180004`，缺失精确 PG `180006` |
| 阶段事件数（`stage_event_count`） | `63` | `63` | `events.jsonl` 共 76 行（63 stage + 13 case） |
| 实测断言数（`assertion_count`） | `4568` | `4568` | 由 `CoexistHarness.check` 真实累计 |
| 失败 / 超时 / 跳过 / 清理错误 | `0` / `0` / `0` / `0` | `0` / `0` / `0` / `0` | `failed = false`，`cleanup_errors = []` |
| 停服前资源归零期限与实测 | 期限 `5000ms` / 实测 `0ms` | 期限 `5000ms` / 实测 `0ms` | Run 1 `resource_counts = [0, 0, 1]`，Run 2 `[0, 0, 0]`，`running_workers/open_contexts/active_executing_queries = 0/0/0`，`copy_out_active_sessions = 0`，`table/query_guards = 0/0` |
| 停服后资源与双监听释放 | `[0, 0, 0]` / 双监听已关闭 | `[0, 0, 0]` / 双监听已关闭 | `pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 删除并查 `information_schema.schemata` 确认消失 |

### 缺口与范围外说明

1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：本机 Homebrew PostgreSQL 18 为 `18.4`（`180004`），已在 PG 18.4 与 MySQL 8.0.46 完成真实双端重放与零偏差差分；待提供 PostgreSQL `18.6`（`180006`）参考实例时用同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 11`。
2. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不替代 RealTiKV 持久化验证（范围外）。

### 脱敏原始证据索引

- 补断言前首次基线运行：`target/pg20-coexist-pg20_11_set_session-79941_59349_1-1798647653610/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 首次完整双端参考运行（Run 1）：`target/pg20-coexist-pg20_11_set_session-82137_59664_1-1798647901235/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 同输入重复复验运行（Run 2）：`target/pg20-coexist-pg20_11_set_session-82518_59701_1-1798647953294/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，验证重复执行自动分配新目录与独立库且清理错误为 `0`）
