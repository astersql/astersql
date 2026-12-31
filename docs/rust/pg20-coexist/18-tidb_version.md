# 任务 18：TiDB 管理函数入口策略（`pg20_coexist_tidb_version`）

验证状态：已完成本地与 PG 18.4 / 本仓库 Go `tidb-server` 参考差分及清理验收（保留 PG 18.6 精确版本缺口，绝不降级伪报）

## 基本信息与测试入口

- **任务编号**：任务 18（批次 2，能力项 `FUNC-MY-ADMIN.tidb_version_entry_policy`）
- **来源任务**：`.plans/2026-12-30-postgresql18-双方言验收补证/plan.md` 与原大计划 20（`.plans/2026-10-24-postgresql18-后续整体实施/20-双方言共存与共享行为验收.md` 路线图第 8 章“共享函数与专属策略”）
- **基线源码 SHA**：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`；首批历史基线 `c84583fd558f6232fb400e19cfeb18aa0fe99a5c` 仅作回溯）
- **目标存储模式**：默认 `CreateAnalyzeSession` 测试存储（RealTiKV 实存储不在本轮范围）
- **Rust 集成测试入口**：`pkg/server/pg_client_integration_test.rs::pg20_coexist_tidb_version`（Rust `task_id = "pg20_18_tidb_version"`）
- **公共 Rust 探针**：`pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe`（传入 `PG20_EXPECTED_TIDB_INFO = astersql_util_printer::GetTiDBInfo()` 与 `PG20_EXPECTED_PG_VERSION = astersql_expression::pg_version()`）
- **共享双入口夹具**：`pkg/server/testdata/pg20_coexist_common.py`
- **Python 双入口验收脚本**：`pkg/server/testdata/pg20_coexist_18_tidb_version.py`
- **核心代码路径核验**：`pkg/server/runtime.rs::ConcreteSessionDriver::open_ctx_with_dialect` → `run_session_worker` → `pkg/expression/builtin.rs::FunctionVisibleInDialect`（PG 下屏蔽 `tidb_version`，MySQL 下放行，零参 `BUILTIN_SPECS` 返回 `ETString` / `SetFlen(tidb_version().len())`）→ `pkg/util/printer/printer.rs::GetTiDBInfo`
- **聚焦验证命令（领取 Cargo 共享槽位后执行）**：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_tidb_version -- --exact --nocapture --test-threads=1
  ```

## 冻结输入

- **同进程双 listener 与三连接拓扑**：
  - PG 连接 `A`、`B`（两个独立物理连接，`dbname=D`，校验 `backend_pid` 互异，均显式配置并回读 `READ COMMITTED` / `read committed`，初始事务态 `I`）。
  - MySQL 连接 `M`（同进程跨方言物理连接，`database=D`，显式配置并回读 `READ COMMITTED` / `READ-COMMITTED` 与 `autocommit = 1`）。
  - 采集完整会话上下文（`server_pid`、`pg_port`、`mysql_port`、`backend_pid`、`connection_id`、`git_sha`、`git_dirty`、角色、有效角色权限 `pg_has_role(..., 'USAGE'/'MEMBER')`、MySQL `SHOW GRANTS`、编码、时区、`search_path`、`sql_mode`、协议版本与隔离级别）。
- **唯一业务对象、哨兵与无遮蔽校验**：
  - 唯一库 `D`：`D.t (id INT PRIMARY KEY, v INT)` 初态 `[(1, 10)]`；哨兵库 `E`：`E.t` 初态 `[(1, 90)]`。
  - 双向读写证明：PG `A` `UPDATE public.t SET v = 18 WHERE id = 1` → MySQL `M` 观测 `D.t = [(1, 18)]` 且 `E.t = [(1, 90)]`；MySQL `M` `UPDATE D.t SET v = 10 WHERE id = 1` → PG `A`/`B` 观测 `public.t = [(1, 10)]` 且 `E.t = [(1, 90)]`，确证 `public.t == D.t` 且 `table` OID > 0。
  - 无同名用户对象遮蔽：核对 `pg_catalog.pg_proc` 中 `proname = 'tidb_version'` 返回 0 行，`information_schema.routines` 中 `LOWER(ROUTINE_NAME) = 'tidb_version'` 返回 0 行。
- **MySQL 入口输入（`PG20_EXPECTED_TIDB_INFO` 必须非空，禁止静默跳过）**：
  - 成功路径：`SELECT TIDB_VERSION() AS v` 与 `SELECT TIDB_VERSION() AS v WHERE false`（覆盖 `COM_QUERY` 与 `COM_STMT_PREPARE` / 同一 `stmt_id` 连续 3 次 `COM_STMT_EXECUTE` 复用，并每次观测 `SELECT @@last_plan_from_cache` 与 `SHOW WARNINGS` 以区分准备语句对象复用和实际计划缓存命中）。
  - 参数个数错误路径：`SELECT TIDB_VERSION(NULL) AS v`（`COM_QUERY` & `COM_STMT_PREPARE`）与 `SELECT TIDB_VERSION(1, 2) AS v`（`COM_QUERY`）。
- **PG 入口拒绝输入（覆盖 `default`/`3.0`/`3.2`、独立双连接 `A`/`B`、Simple Q、Extended `PQprepare`/`PQexecParams`、RawPgWire `3.0`/`3.2`、`WHERE false` 与显式 `BEGIN`）**：
  - 核心 4 形式：`SELECT tidb_version() AS v`、`SELECT pg_catalog.tidb_version() AS v`、`SELECT tidb_version(NULL::text) AS v`、`SELECT pg_catalog.tidb_version(NULL::text) AS v`（及各自 `WHERE false` 变体）。
  - 带类型参数重绑定形式：`SELECT tidb_version($1::text) AS v`、`SELECT pg_catalog.tidb_version($1::text) AS v`（`PQprepare` + `PQexecParams` 分别绑定 `"probe_arg"` 与 `NULL`，并配以合法 `SELECT $1::text AS v` 重绑定 `"alpha"` → `NULL` → `"beta"` 证明扩展协议恢复）。
- **双向交错**：
  - `PG → MySQL → PG` 3 轮：A/B 拒绝 4 种核心形式及 `$1::text` → M `COM_QUERY` & 复用 `COM_STMT_EXECUTE` `TIDB_VERSION()` → A/B 合法恢复（`SELECT 1::int4`、`SELECT coalesce(NULL::int4, 7::int4)`、`SELECT version()` 与准备语句重绑定）+ 全量快照比对。
  - `MySQL → PG → MySQL` 3 轮：M `TIDB_VERSION()` 成功 & `TIDB_VERSION(NULL)` 报 `1582/42000` → PG A 显式事务报错入 `E` 后 `ROLLBACK`、PG B 事务外报错保持 `I` → M `COM_QUERY` 与复用 `COM_STMT_EXECUTE` 立即恢复 + A/B 恢复 + 全量快照比对。

## 逐方言预期值、元数据与阶段断言

1. **MySQL 成功与准备语句复用（`t18_mysql_tidb_version_com_query`、`t18_mysql_tidb_version_prepared_reuse`，2 项）**
   - 值非 `NULL`、非空、逐字精确等于 `PG20_EXPECTED_TIDB_INFO`（232 字节），包含 `Release Version:`、`Edition:`、`Kernel Type:`。
   - 完整 11 项 `ColumnDefinition41` 元数据：`catalog="def"`, `schema=""`, `table=""`, `org_table=""`, `name="v"`, `org_name=""`, `type_code=253 (MYSQL_TYPE_VAR_STRING)`, `flags=1 (MYSQL_NOT_NULL_FLAG)`, `charset=46 (utf8mb4_bin)`, `length=928 (232 * 4)`, `decimals=31`, `warnings=0`。`WHERE false` 返回 0 行且 11 项列元数据与非空查询完全一致。
   - 准备对象复用与计划缓存实测区分：同一 `stmt_id=1` 连续执行 3 次 `COM_STMT_EXECUTE`，第 1 次 `prepared_object_reused=false, last_plan_from_cache="0", show_warnings=[]`；第 2、3 次 `prepared_object_reused=true, last_plan_from_cache="1", show_warnings=[]`。
2. **MySQL 参数个数错误与双入口恢复（`t18_mysql_tidb_version_arity_com_query`、`t18_mysql_tidb_version_arity_prepared`，2 项）**
   - `TIDB_VERSION(NULL)` 与 `TIDB_VERSION(1, 2)` 均返回 `error_code = 1582`, SQLSTATE `42000`, `columns = []`, `rows = []`, 消息含 `parameter count`；准备语句在 `com_stmt_prepare` 阶段即报错拒绝。
   - 错误后原 MySQL 连接立即执行 `SELECT TIDB_VERSION() AS v` 与 `D.t` 查询恢复，PG `A`/`B` 均正常查询恢复。
3. **PG 名称封门 `42883` 与双连接/显式事务/原帧校验（`t18_pg_reject_ab_core_{default,3.0,3.2}` 3 项 + `t18_pg_reject_ab_params_rebind_{default,3.0,3.2}` 3 项 + `t18_pg_reject_explicit_tx_{default,3.0,3.2}` 3 项 + `t18_pg_raw_wire_reject_{3.0,3.2}` 2 项，共 11 项）**
   - 全部 6 种形式及 `WHERE false` 均在分析/解析阶段返回 `PGRES_FATAL_ERROR`，`C = "42883"`, `S = "ERROR"`, `V = "ERROR"`, `H` 非空、`P` 非空、无 `D`、`fields = []`、`rows = []`，且错误字段绝不泄露任何 `Release Version:` / `Edition:` / `Kernel Type:` / `GetTiDBInfo` 构建信息。
   - RawPgWire `3.0` 与 `3.2` 均严格返回 `[E, Z]`（无 `T`/`D`/`C`/`1`/`t`/`n` 帧），后续 `SELECT 1::int4 AS v` 恢复为 `[T, D, C, Z]`。
   - 显式 `BEGIN` 内报错进入 `E` 态期间，独立 PG 连接 `B` 保持 `I` 且正常读写，MySQL `M` 的 `SELECT TIDB_VERSION() AS v` 保持正常；`A` 执行 `ROLLBACK` 回到 `I` 并恢复 `SELECT 1::int4`、`SELECT coalesce(NULL::int4, 7::int4)` 与 `SELECT version()`（保持 `PostgreSQL ...` 且不等于裸 `GetTiDBInfo()`）。
4. **双向交错与无副作用（`t18_interleave_pg_mysql_pg`、`t18_interleave_mysql_pg_mysql`，2 项）**
   - 正反向各 3 轮交错全部保持策略边界与列元数据稳定；每轮前后快照完全一致（角色、有效角色权限 `pg_has_role`、MySQL `SHOW GRANTS`、`search_path`、`sql_mode`、隔离级别、`version()`、`D.t = [(1, 10)]`、`E.t = [(1, 90)]`）。
5. **参考端真实重放与差分**
   - **本仓库 Go `tidb-server`（`-store=unistore`，隔离临时实例，`handshake = "8.0.11-TiDB-v8.4.0-this-is-a-placeholder"`，未用普通 MySQL 替代）**：真实重放 `COM_QUERY`、`WHERE false`、`COM_STMT_PREPARE` + 3 次 `COM_STMT_EXECUTE`、`TIDB_VERSION(NULL)` / `TIDB_VERSION(1, 2)`（`COM_QUERY` & `COM_STMT_PREPARE`）及恢复查询；11 项 `ColumnDefinition41`（`type_code=253`, `flags=1`, `charset=46`, `length=928`, `decimals=31`）与 `1582 / 42000` 错误阶段、错误码和消息**零差异（`deltas = {}`）**。
   - **PostgreSQL 18.4（`server_version_num = 180004`，隔离临时实例）**：双独立连接 + RawPgWire `3.0`/`3.2` 完整重放核心 4 形式、`WHERE false`、`$1::text`、显式事务 `E → ROLLBACK → I` 与 `[E, Z]` 原帧；`42883`、`S/V/H/P/no-D` 及消息/位置**零差异（`deltas = {}`）**。因版本为 `180004` 而非目标 `180006`，记为 `non_target_version_replayed`，不计入 `full_diff_and_cleanup_unique`。

## 运行期实测证据（2026-12-30）

### 首次现状基线观测（补断言前）

- 沙盒内执行触碰 `127.0.0.1` 连接权限拦截（`PermissionError: [Errno 1] Operation not permitted`），随后仅对测试运行命令使用沙盒外运行；原脚本首次基线观测退出码 `0`（`1 passed`，证据目录 `target/pg20-coexist-pg20_18_tidb_version-82767_59749_1-1798647990127`），但暴露了如下缺口：`task_id` 漂移（`18-tidb_version` vs Rust `pg20_18_tidb_version`）、`assertion_count = 0`、`stage_event_count = 0`、准备/清理/单端参考被误计入 `business_unique`、`PG20_EXPECTED_TIDB_INFO` 缺失时会静默跳过相等校验、缺少 11 字段 MySQL 列元数据与 `WHERE false` / `@@last_plan_from_cache` 区分、缺少独立 PG 双连接 A/B 与双向读写/遮蔽校验、缺少 `$1::text` 重绑定及 RawPgWire 3.0 帧校验、缺少反向交错与独立连接后置清理验证。
- 补断言过程中观测到两项实际运行特征并已在脚本中准确适配（无生产缺陷，未修改共享 Rust 文件）：
  1. `CreateAnalyzeSession` 下由 MySQL `CREATE DATABASE` 创建的库未执行 PG database ACL 迁移，调用 `has_database_privilege`/`has_schema_privilege`/`has_table_privilege` 会返回 `0A000: database ACL requires explicit migration`，改用 `pg_has_role(current_user, current_user, 'USAGE'/'MEMBER')` + `session_user`/`current_user`/`current_role` + MySQL `SHOW GRANTS` + 实际 `public.t` 读写完成角色与有效权限快照。
  2. AsterSQL PG `SELECT version()` 返回 `PostgreSQL 18.0 (AsterSQL) compatibility\nRelease Version: ...`（等于 `PG20_EXPECTED_PG_VERSION` 且严格不等于裸 `GetTiDBInfo()`）；管理内容防泄露断言集中校验在所有 PG `42883` 错误字段中。

### 补齐断言后验证执行记录（首次完整双端参考 + 同输入重复复验）

- **代码基线**：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）
- **Cargo 共享槽位**：`slot-1`
- **绝对路径 `CARGO_TARGET_DIR`**：`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`
- **`PG_LIBPQ_LIBRARY`**：`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq_version = 180000`）
- **参考环境**：本机隔离临时目录启停 PostgreSQL 18.4（`server_version_num = 180004`）与本仓库 Go 离线编译（`GOPROXY=off go build ./cmd/tidb-server`）启动的 `tidb-server -store=unistore`（`8.0.11-TiDB-v8.4.0-this-is-a-placeholder`），退出 `trap` 自动停服并删除临时目录及临时二进制，无 DSN 或口令落盘
- **实际命令**：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_tidb_version -- --exact --nocapture --test-threads=1
  ```
- **退出码**：首次完整运行 `0`（耗时 `1.37s`）；同输入重复复验 `0`（耗时 `1.41s`）
- **Rust 测试数**：`1 passed; 0 failed; 0 ignored; 1366 filtered out`

### 有效计数、清理与缺口汇总（交大计划 21 消费）

| 指标 | 首次完整运行 | 同输入重复复验 | 说明 |
| --- | --- | --- | --- |
| `passed` / `unique` / `raw_case_records` | `21` / `21` / `21` | `21` / `21` / `21` | `duplicate_case_ids = []`（17 业务 + 3 探测/参考 + 1 清理） |
| 有效唯一业务场景数（`business_unique`） | `17` | `17` | MySQL 4 + PG 11（core×3 + params×3 + tx×3 + wire×2）+ 双向交错 2 |
| 本地通过唯一业务数（`local_passed_unique`） | `17` | `17` | 全部 17 项本地跨方言断言通过 |
| 已重放双端参考唯一业务数（`reference_replayed_unique`） | `17` | `17` | PG 18.4（双连接 + 3.0/3.2 raw wire）+ 本仓库 Go `tidb-server` 真实重放零差异 |
| 非目标 PG 版本参考且清理通过数（`non_target_pg_diff_and_cleanup_unique`） | `17` | `17` | PG 18.4 + Go `tidb-server` 零差异差分与独立连接清理全部通过 |
| 完整精确参考（PG 18.6 + TiDB）且清理通过数（`full_diff_and_cleanup_unique`） | `0` | `0` | 本机仅有 PG `180004`，缺失精确 PG `180006` |
| 阶段事件数（`stage_event_count`） | `23` | `23` | `events.jsonl` 共 44 行（23 stage + 21 case），脱敏审计通过 |
| 实测断言数（`assertion_count`） | `5969` | `5969` | 由 `CoexistHarness.check` 真实累计 |
| 失败 / 超时 / 跳过 / 清理错误 | `0` / `0` / `0` / `0` | `0` / `0` / `0` / `0` | `failed = false`，`cleanup_errors = []` |
| 停服前资源归零期限与实测 | 期限 `5000ms` / 实测 `0ms` | 期限 `5000ms` / 实测 `0ms` | `resource_counts = [0, 0, 0]`，`copy_out_active_sessions = 0`，`table/query_guards = 0/0` |
| 停服后资源与双监听释放 | `[0, 0, 0]` / 双监听已关闭 | `[0, 0, 0]` / 双监听已关闭 | `pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 删除并查 `information_schema.schemata` 确认消失 |

### 缺口与说明

1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：本机 Homebrew PostgreSQL 18 为 `18.4`（`180004`），已在 PG 18.4 与本仓库 Go `tidb-server`（unistore）完成真实双端重放且零差异；提供 PostgreSQL `18.6`（`180006`）参考实例后以同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 17`。
2. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不替代 RealTiKV 持久化验证（范围外）。

### 脱敏原始证据索引

- 补断言前现状基线观测：`target/pg20-coexist-pg20_18_tidb_version-82767_59749_1-1798647990127/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 首次完整双端参考运行：`target/pg20-coexist-pg20_18_tidb_version-89968_60416_1-1798648489394/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 同输入重复复验运行：`target/pg20-coexist-pg20_18_tidb_version-90449_60527_1-1798648528035/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，验证每次重跑自动分配新目录与独立库且清理错误为 `0`）
