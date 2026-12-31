# 任务 21：VERSION 构建身份缓存隔离（`pg20_coexist_version`）

验证状态：已完成本地修复与 PG 18.4 / MySQL 8.0.46 双端参考差分及清理验收（保留 PG 18.6 精确版本缺口，绝不降级伪报）

## 基本信息与测试入口

- **任务编号**：任务 21（批次 2，能力域 `FUNC-SYS-IDENTITY`）
- **来源计划**：`.plans/2026-12-30-postgresql18-双方言验收补证/plan.md` 与 `21-VERSION构建身份缓存隔离.md`（承接大计划 20 `.plans/2026-10-24-postgresql18-后续整体实施/20-双方言共存与共享行为验收.md`）
- **基线源码 SHA**：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）
- **目标存储模式**：默认 `CreateAnalyzeSession` 测试存储（RealTiKV 不在本轮范围）
- **Rust 集成测试入口**：`pkg/server/pg_client_integration_test.rs::pg20_coexist_version`（Rust `task_id = "pg20_21_version"`）
- **新增独立回归单测**：`pkg/server/pg_query_test.rs::pg20_21_mysql_version_arity_1582`
- **公共 Rust 探针**：`pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe`（注入 `PG20_EXPECTED_PG_VERSION = astersql_expression::pg_version()` 与 `PG20_EXPECTED_MYSQL_VERSION = astersql_parser_mysql::r#const::ServerVersion()`）
- **共享双入口夹具**：`pkg/server/testdata/pg20_coexist_common.py`
- **Python 双入口验收脚本**：`pkg/server/testdata/pg20_coexist_21_version.py`
- **核心代码路径核验与最小局部修复**：
  - `pkg/server/runtime.rs::ConcreteSessionDriver::open_ctx_with_dialect` → `run_session_worker`
  - `pkg/expression/builtin_info.rs::pg_version()`（拼接 `pg_server_version() = "18.0 (AsterSQL)"` 与 `tidb_version() = printer::GetTiDBInfo()`）与 `version()`（委托 `pkg/parser/mysql/const.rs::ServerVersion()` = `"8.0.11-TiDB-v8.4.0-this-is-a-placeholder"`）
  - `pkg/session/plan_cache_runtime.rs::dialect_plan_cache_key`（按 `mysql:` / `postgresql:` 隔离共享计划缓存键）
  - **本项实测修复（最小局部接线）**：在 `pkg/session/runtime/planning.rs:3651` 的 MySQL 预执行 arity 校验白名单（`validate_function_visibility`）增补 `| "version"`，对齐 Go `ErrIncorrectParameterCount` (`mysql.ErrWrongParamcountToNativeFct = 1582`)，避免 `SELECT VERSION(1) AS v` / `COM_STMT_PREPARE` 落入 `pkg/session/runtime/relational_value.rs:2725-2726` 的 `session_error("validate native VERSION", error)` 后丢失 `[expression:1582]` 标识并被 `pkg/server/conn.rs:272` 兜底为 `(1105, b"HY000")`；并在 `pkg/server/pg_query_test.rs` 补充独立回归单测 `pg20_21_mysql_version_arity_1582`。
- **聚焦验证命令（领取 Cargo 共享槽位后执行）**：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg20_21_mysql_version_arity_1582 -- --exact --nocapture --test-threads=1
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_version -- --exact --nocapture --test-threads=1
  ```

## 冻结输入

- **同进程双 listener 与四连接拓扑**：
  - PG 物理连接 `A`、`B`（`backend_pid` 互异，`dbname=D`，显式配置并回读 `READ COMMITTED` / `read committed`，初始事务态 `I`）与 MySQL 物理连接 `M1`、`M2`（`connection_id` 互异，`database=D`，显式配置并回读 `READ COMMITTED` / `READ-COMMITTED`、`autocommit=1`）。
  - 分别记录同进程 `server_pid`、`git_sha`、`git_dirty`、PG 启动参数 `server_version = "18.0 (AsterSQL)"` / `server_version_num = 180000`、MySQL 握手版本 `m1.server_version == m2.server_version`、角色（`session_user` / `current_user` / `current_role` / `CURRENT_USER()`）、有效角色权限（`pg_has_role(..., 'USAGE'/'MEMBER')` 与 MySQL `SHOW GRANTS`）、编码、时区、`search_path`、`sql_mode` 与隔离级别。
  - 强制要求 `PG20_EXPECTED_PG_VERSION` 与 `PG20_EXPECTED_MYSQL_VERSION` 均非空（禁止静默跳过）。
- **唯一对象、双向映射与无遮蔽校验**：
  - 唯一库 `D`：`D.t (id INT PRIMARY KEY, v INT)` 初态 `[(1, 10)]`；哨兵库 `E`：`E.t` 初态 `[(1, 90)]`。
  - 双向读写证明：PG `A` `UPDATE public.t SET v = 21 WHERE id = 1` → MySQL `M1`/`M2` 读 `D.t = [(1, 21)]` 且 `E.t = [(1, 90)]` → MySQL `M1` `UPDATE D.t SET v = 10 WHERE id = 1` → PG `A`/`B` 读 `public.t = [(1, 10)]` 且 `E.t = [(1, 90)]`，并核 `public.t` `table_oid > 0` 与 `information_schema.tables`。
  - 无同名用户对象遮蔽：PG 查 `pg_catalog.pg_proc` 关联 `pg_catalog.pg_namespace` 确认 `n.nspname <> 'pg_catalog'` 无 `version`；MySQL 查 `information_schema.routines` 确认 `LOWER(ROUTINE_NAME) = 'version'` 为空。
- **冷路径、原帧与跨连接缓存隔离输入**：
  - PG 冷路径（`default`/`3.0`/`3.2`）：`SELECT version() AS v`、`SELECT pg_catalog.version() AS v`、`SELECT version() AS v WHERE false`、`SELECT COALESCE(version(), NULL::text) AS v`、`SELECT version() AS v FROM public.t ORDER BY id`。
  - MySQL 冷路径：`COM_QUERY`（`version()`、`VERSION()`、`WHERE false`、`FROM D.t`）与 `COM_STMT_PREPARE`/`COM_STMT_EXECUTE` 连续 3 次执行（每次记录 `@@last_plan_from_cache` 与 `SHOW WARNINGS`）。
  - RawPgWire `3.0` & `3.2`：`Parse` + `Describe('S')` + `Sync`、`Bind`/`Describe('P')`/`Execute`（文本 `0` 与二进制 `1`）、`Parse("SELECT version(1::int4) AS v")` + `Sync`（严格 `[E, Z('I')]`）、`Close('S')` + `Sync`。
  - 4 轮跨连接同 SQL `SELECT version() AS v` 交错（`ver_shared`，零参数，`pg_a`/`m1` 文本 `P->M->P`/`M->P->M`，`pg_b`/`m2` 二进制 `P->M->P`/`M->P->M`）+ 2 轮带参数重绑定交错（PG `SELECT version() AS v, $1::int4 AS p`、MySQL `SELECT version() AS v, ? AS p`，依次重绑 `1 -> NULL -> 2`）+ 交错后新鲜重连 `pg_fresh`/`m_fresh`。
- **边界错误与恢复输入**：
  - PG：`SELECT version(1::int4) AS v`、`SELECT version(NULL::text) AS v`、`SELECT pg_catalog.version(1::int4) AS v`（Simple Q、Extended `PQprepare`、显式 `BEGIN -> 42883 -> E -> 25P02 -> ROLLBACK -> I`），期间校验 `pg_b` 与 `m1` 健康无污染，恢复后 `pg_a` 执行常量与 `ver_shared`。
  - MySQL：`SELECT VERSION(1) AS v`、`SELECT VERSION(NULL) AS v`（`COM_QUERY`、`COM_STMT_PREPARE`、显式 `BEGIN -> error -> ROLLBACK`），断言 `1582 / 42000`、零列零行，以及 `m2`/`pg_a` 隔离与 `m1` 恢复。

## 逐方言预期值、元数据、错误链与阶段断言

1. **同进程身份、无遮蔽与双向映射探测（`identity-and-snapshot-before`，`category="probe"`）**
   - 核验 `pg_a != pg_b`、`m1 != m2`、`pg_startup_server_version = "18.0 (AsterSQL)"` / `180000`、`mysql_handshake = "8.0.11-TiDB-v8.4.0-this-is-a-placeholder"`、无同名用户函数遮蔽、`10 -> 21 -> 10` 双向读写与哨兵 `E.t = [(1, 90)]`。
2. **PG 冷路径与构建身份（`pg-version-cold-{default,3.0,3.2}`，3 项 `category="business"`）**
   - 返回非 `NULL` `text`（7 项 `RowDescription`：`name="v", oid=25, size=-1, mod=-1, format=0, table=0, attribute=0`，与 PG 18.4 `field_deltas = {}`），值精确等于 `PG20_EXPECTED_PG_VERSION`（包含 `"PostgreSQL 18.0 (AsterSQL) compatibility"`、`Release Version:`、`Edition:`、`Kernel Type:`），不等于 MySQL 握手版本，且与参考 PG 18.4 `version()` 严格区分（`distinct_from_ref_pg_build = true`）。
3. **MySQL 冷路径与计划缓存观测（`mysql-version-cold-com-query`、`mysql-version-cold-prepared`，2 项 `category="business"`）**
   - 返回非 `NULL` `MYSQL_TYPE_VAR_STRING(253)`，值精确等于握手版本与 `PG20_EXPECTED_MYSQL_VERSION`（`"8.0.11-TiDB-v8.4.0-this-is-a-placeholder"`），绝不含 `"PostgreSQL 18.0 (AsterSQL)"`。
   - 完整 11 项 `ColumnDefinition41`：`catalog="def", schema="", table="", org_table="", name="v", org_name="", type_code=253, flags=1 (NOT_NULL), charset=46, length=160 (40*4), decimals=31, warnings=0`。与 MySQL 8.0.46 参考比对核心契约一致，字符集与长度差异（`charset: 46 vs 45`, `length: 160 vs 24`）透明记录于 `metadata_deltas`。
   - `COM_STMT_PREPARE` + 3 次 `COM_STMT_EXECUTE`（同 `stmt_id = 1`）：实测 `cache_sequence = ["0", "1", "1"]`、`reused_sequence = [false, true, true]`、`show_warnings = []`，清晰区分准备对象复用与计划缓存命中。
4. **RawPgWire 3.0 & 3.2（`pg-raw-wire-{3.0,3.2}-version`，2 项 `category="business"`）**
   - `Parse + Describe('S') + Sync` 严格返回 `[1, t, T, Z('I')]`、`ParameterDescription = []`、`RowDescription` 与 PG 18.4 `field_deltas = {}`；文本/二进制 `Bind + Describe('P') + Execute + Sync` 返回 `[2, T, D, C, Z('I')]`（273 字节载荷）；`Parse("SELECT version(1::int4) AS v")` 严格返回 `[E, Z('I')]`（`42883`, `S=ERROR`, `V=ERROR`, `H`, `P`, no `D`）；`Close('S')` 返回 `[3, Z('I')]`。
5. **跨连接交错缓存隔离、重绑定与重连（`round-{1..4}-*` 4 项 + `interleave-param-rebind-*` 2 项 + `reconnect-identity-persistence` 1 项，共 7 项 `category="business"`）**
   - 同 SQL `SELECT version() AS v` 在 `pg_a`/`pg_b`（文本/二进制）与 `m1`/`m2`（`last_plan_from_cache` 冷 `0` → 热 `1`，显式跟踪 `(conn, stmt_id)` 复用与 `pg_plan_cache_hit_direct_counter = "not_exposed_on_pg_dialect"`）间正反向交错零串味；带参数重绑定 `1 -> NULL -> 2` 与交错后新鲜重连均保持各自真实构建身份。
6. **PG 与 MySQL 参数错误隔离及恢复（`pg-arity-42883-and-recovery`、`mysql-arity-1582-and-recovery`，2 项 `category="business"`）**
   - PG：`version(1::int4)`、`version(NULL::text)`、`pg_catalog.version(1::int4)`、`PQprepare` 与显式 `BEGIN -> 42883 -> E -> 25P02 -> ROLLBACK -> I` 全部与 PG 18.4 诊断语义一致，期间 `pg_b` 与 `m1` 无污染，恢复后 `ver_shared` 正常。
   - MySQL（修复 `planning.rs` 后实测通过）：`SELECT VERSION(1) AS v`、`SELECT VERSION(NULL) AS v`、`COM_STMT_PREPARE("SELECT VERSION(1) AS v")`（于 `com_stmt_prepare` 阶段）及显式 `BEGIN -> error -> ROLLBACK` 均返回 `error_code = 1582, sqlstate = "42000", message = "[expression:1582]Incorrect parameter count in the call to native function 'version'"`、`columns = []`、`rows = []`，与 MySQL 8.0.46 参考端错误码/SQLSTATE/准备失败阶段完全一致；期间 `m2` 与 `pg_a` 无污染，`m1` 经 `COM_QUERY` 与复用准备语句立即恢复。
7. **独立后置连接清理校验（`cleanup-and-snapshot-after`，`category="cleanup"`）**
   - 核验四连接前后全量快照一致并关闭全部准备语句与工作连接后，新建独立 `pg_verify`、`m_verify` 验证 `public.t`/`D.t = [(1, 10)]`、`E.t = [(1, 90)]`、无遮蔽函数、双方 `version()` 身份未漂移及 `PING` 正常，随后标记全部 16 项业务场景 `cleanup_verified = true`。

## 运行期实测证据（2026-12-30）

### 修复前缺陷复现（首次基线与补断言后双端参考实测）

- 补断言前基线运行（`target/pg20-coexist-pg20_21_version-92861_60859_1-1798648776197/`）与补断言后双端参考运行（`target/pg20-coexist-pg20_21_version-96474_61311_1-1798649150909/`）均复现了同一生产缺陷：MySQL 入口执行 `SELECT VERSION(1) AS v` 返回 `error_code = 1105, sqlstate = "HY000", message = "validate native VERSION: Incorrect parameter count in the call to native function 'version'"`，而同一运行中 MySQL 8.0.46 参考端返回 `1582 / 42000`。

### 修复后验证执行记录（回归单测 + 连续两轮双端参考复验）

- **代码基线**：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`，含本项 `pkg/session/runtime/planning.rs` 1 行修复与 `pkg/server/pg_query_test.rs` 回归单测，已对两文件运行 `rustfmt --edition 2024 --config skip_children=true`）
- **Cargo 共享槽位**：`slot-1`
- **绝对路径 `CARGO_TARGET_DIR`**：`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`
- **`PG_LIBPQ_LIBRARY`**：`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq_version = 180000`）
- **参考环境**：隔离临时目录 `/tmp/pg20_ref_t21.XXXXXX` 启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46（退出由 `trap` 停服并删除临时目录，已核验无残留、脱敏审计通过）
- **新增回归单测**：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg20_21_mysql_version_arity_1582 -- --exact --nocapture --test-threads=1
  ```
  - 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1368 filtered out`（`0.74s`）
- **双入口验收测试（同输入连续执行两轮）**：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_version -- --exact --nocapture --test-threads=1
  ```
  - Run 1：退出码 `0`，`1 passed; 0 failed; 0 ignored; 1368 filtered out`（`1.31s`）
  - Run 2（同输入重复复验）：退出码 `0`，`1 passed; 0 failed; 0 ignored; 1368 filtered out`（`0.90s`）

### 有效计数、清理与缺口汇总（交大计划 21 消费）

| 指标 | Run 1 实测值 | Run 2（复验）实测值 | 说明 |
| --- | --- | --- | --- |
| `passed` / `unique` / `raw_case_records` | `20` / `20` / `20` | `20` / `20` / `20` | `duplicate_case_ids = []`（16 业务 + 3 探测/参考 + 1 独立清理） |
| 有效唯一业务场景数（`business_unique`） | `16` | `16` | PG 冷×3 + MySQL 冷×2 + RawPgWire×2 + 交错×4 + 重绑×2 + 重连×1 + PG/MySQL 错误恢复×2 |
| 本地通过唯一业务数（`local_passed_unique`） | `16` | `16` | 全部 16 项本地跨方言断言通过 |
| 已重放双端参考唯一业务数（`reference_replayed_unique`） | `16` | `16` | PG 18.4（双连接 + RawPgWire 3.0/3.2）+ MySQL 8.0.46（双连接）真实重放 |
| 非目标 PG 版本参考且清理通过数（`non_target_pg_diff_and_cleanup_unique`） | `16` | `16` | PG 18.4 + MySQL 8.0.46 语义/格式契约差分与独立连接清理全通过 |
| 完整精确参考（PG 18.6 + MySQL 8）且清理通过数（`full_diff_and_cleanup_unique`） | `0` | `0` | 本机仅有 PG `180004`，缺失精确 PG `180006` |
| 阶段事件数（`stage_event_count`） | `18` | `18` | `events.jsonl` 共 38 行（18 stage + 20 case），脱敏审计通过 |
| 实测断言数（`assertion_count`） | `1942` | `1942` | 由 `CoexistHarness.check` 真实累计 |
| 失败 / 超时 / 跳过 / 清理错误 | `0` / `0` / `0` / `0` | `0` / `0` / `0` / `0` | `failed = false`，`cleanup_errors = []` |
| 停服前资源归零期限与实测 | 期限 `5000ms` / 实测 `0ms` | 期限 `5000ms` / 实测 `0ms` | `running_workers/open_contexts/active_executing_queries = 0/0/0`，`copy_out_active_sessions = 0`，`table/query_guards = 0/0` |
| 停服后资源与双监听释放 | `[0, 0, 0]` / 双监听已关闭 | `[0, 0, 0]` / 双监听已关闭 | `pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 删除并查 `information_schema.schemata` 确认消失 |

### 缺口与范围外说明

1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：本机 Homebrew PostgreSQL 18 为 `18.4`（`180004`），已在 PG 18.4 与 MySQL 8.0.46 完成真实双端重放与契约差分；提供 PostgreSQL `18.6`（`180006`）参考实例后以同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 16`。
2. PG 方言未暴露类似 MySQL `@@last_plan_from_cache` 的计划缓存命中计数器，因此脚本将命名准备语句对象复用与计划缓存直接命中显式区分记录，不混淆二者。
3. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不替代 RealTiKV 持久化验证（范围外）。

### 脱敏原始证据索引

- 修复前基线复现（补断言前）：`target/pg20-coexist-pg20_21_version-92861_60859_1-1798648776197/`
- 修复前双端参考复现（补断言后）：`target/pg20-coexist-pg20_21_version-96474_61311_1-1798649150909/`
- 修复后首次完整双端参考复验（Run 1）：`target/pg20-coexist-pg20_21_version-3949_62481_1-1798650006294/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，已通过脱敏审计）
- 修复后同输入重复复验（Run 2）：`target/pg20-coexist-pg20_21_version-4037_62504_1-1798650008022/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，已通过脱敏审计）
