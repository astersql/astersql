# 任务 19：PG 类型内省入口策略（`pg20_coexist_pg_typeof`）

验证状态：已完成本地与 PG 18.4 / MySQL 8.0.46 双端参考差分及清理验收（保留 PG 18.6 精确版本缺口，绝不降级伪报）

## 测试入口与产物

- Rust 集成测试入口：`pkg/server/pg_client_integration_test.rs::pg20_coexist_pg_typeof`（Rust `task_id = "pg20_19_pg_typeof"`）
- 公共 Rust 探针：`pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe`
- 共享双入口夹具：`pkg/server/testdata/pg20_coexist_common.py`
- Python 协议采集脚本：`pkg/server/testdata/pg20_coexist_19_pg_typeof.py`
- 计划来源：`.plans/2026-12-30-postgresql18-双方言验收补证/plan.md` 与 `19-PG类型内省入口策略.md`
- 能力域：`FUNC-SYS-TYPEOF`（函数注册与入口路由经 `pkg/server/runtime.rs::ConcreteSessionDriver::open_ctx_with_dialect`、`pkg/expression/builtin.rs` 与 `pkg/session/runtime/query.rs`；与 `pkg/server/pg_query_test.rs`、`pkg/expression/pg08_30_test.rs` 一致，本轮无生产代码修改）
- 聚焦验证命令（领取 Cargo 共享槽位后执行）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_pg_typeof -- --exact --nocapture --test-threads=1
  ```

## 冻结输入

- **同 Server 双入口实例**：同一 AsterSQL `Server` 同时暴露 PostgreSQL 与 MySQL 临时 TCP listener，共享 `Domain`（存储模式：`CreateAnalyzeSession` 测试存储，不冒充 RealTiKV）；运行期采集并记录 `server_pid`、`pg_port`、`mysql_port`、`pg_a`/`pg_b` 独立 `backend_pid`（`pg_a != pg_b`）、`mysql_m` `connection_id`、`git_sha`、`git_dirty`、角色（`session_user` / `current_user` / `current_role` / `CURRENT_USER()`）、编码、时区、`search_path`、`sql_mode`、协议与实际隔离级别。
- **唯一对象夹具、无遮蔽核验与双向映射**：
  - 业务库 `D`、哨兵库 `E`，均含表 `t (id INT PRIMARY KEY, v INT)`，初态 `D.t = [(1, 10)]`、`E.t = [(1, 90)]`；清理守卫在首个 `CREATE DATABASE` 之前登记。
  - 双向映射核验：PG 连接 `A`、`B` 连接 `dbname=D`，核验 `current_database() == D`、`current_schema() == 'public'`、`information_schema.tables` 包含 `(D, t)` 与 `(E, t)`、`public.t` 字段 `table_oid > 0`；经 PG 更新 `public.t` `10 -> 19` 后 MySQL `D.t` 立即读到 `19` 且 `E.t` 保持 `90`，再经 MySQL 恢复 `19 -> 10` 后 PG `A`/`B` 读回 `10`。
  - 隔离级别与初始态：PG `A`/`B` 为 `read committed` 且初始 `tx_status = I`，MySQL `M` 为 `READ-COMMITTED` 且 `autocommit = 1`。
  - 无同名用户对象遮蔽：PG 查 `pg_catalog.pg_proc` 关联 `pg_catalog.pg_namespace` 确认 `n.nspname <> 'pg_catalog'` 无 `pg_typeof`；MySQL 查 `information_schema.routines` 确认 `LOWER(ROUTINE_NAME) = 'pg_typeof'` 为空，排除同名用户函数遮蔽。
- **PG 静态与重绑输入（libpq `default`/`3.0`/`3.2` + 独立 `RawPgWire` `3.0`/`3.2`）**：
  - 静态调用（Simple Q、零行 `WHERE false` 元数据校验、Extended `PQprepare`/`PQdescribePrepared`/`PQexecPrepared` 文本 `0` 与二进制 `1` 输出）：
    - `SELECT pg_typeof(1::int4) AS v`
    - `SELECT pg_typeof(NULL::int4) AS v`
    - `SELECT pg_catalog.pg_typeof(1::int4) AS v`
    - `SELECT pg_catalog.pg_typeof(NULL::int4) AS v`
  - 准备语句重绑：`SELECT pg_typeof($1::int4) AS v`（`param_types = [23]`，单次 `PQprepare` 后跨全部 `4 × 3 = 12` 次执行复用同一命名准备语句对象），依次重绑 `1 -> NULL -> 2`，覆盖参数格式（文本 `0` / 二进制 `1`）× 结果格式（文本 `0` / 二进制 `1`）全部 4 种组合；每次 `NULL` 重绑后立即回查同连接角色/权限/设置与 `public.t`/`D.t`/`E.t` 有序行值。
  - 准备对象复用与计划缓存区分：记录命名准备语句对象复用次数（`prepared_object_reused = true`），同时显式标注 PG 方言未暴露 MySQL `@@last_plan_from_cache` 计划缓存命中计数器（`plan_cache_hit_direct_counter = "not_exposed_on_pg_dialect"`），不把准备对象复用混同为计划缓存命中。
- **PG 边界错误输入**：
  - `SELECT pg_typeof() AS v`：Simple Q、Extended（`PQprepare`）、RawPgWire `3.0`/`3.2`（`Parse`+`Sync` 与显式事务内）、显式 `BEGIN -> 42883 -> tx='E' -> 25P02 -> ROLLBACK -> tx='I' -> 恢复查询`，同步确认 `pg_b` 与 `M` 未受污染。
  - `SELECT pg_typeof('bad'::int4) AS v`：显式 `BEGIN -> 22P02 -> tx='E' -> ROLLBACK -> tx='I' -> 恢复查询`，证明参数转换错误在类型内省阶段如实抛出且无伪成功帧。
- **MySQL 名称策略拒绝与恢复输入**：
  - `SELECT pg_typeof(1) AS v`、`SELECT pg_typeof(NULL) AS v` 及参数化 `SELECT pg_typeof(?) AS v`（分别绑定 `1` 与 `NULL`）：覆盖 `COM_QUERY`、`COM_STMT_PREPARE`/`COM_STMT_EXECUTE`、显式 `BEGIN -> 拒绝 -> ROLLBACK -> 恢复`。
  - 恢复查询：`SELECT 1 AS v`（核 `ColumnDefinition41` 与 `warnings = 0`）及 `D.t`/`E.t` 有序读，同步确认 PG `A`/`B` 不受影响。
- **跨入口双向交替输入**：2 轮完整 `PG -> MySQL -> PG` 与 `MySQL -> PG -> MySQL`，混用常量（`pg_catalog.pg_typeof(NULL::int4)`）与复用准备语句（`pg_a`/`pg_b` 文本/二进制重绑 `NULL`/`1`/`2`）及 MySQL `COM_QUERY`/`COM_STMT_PREPARE` 拒绝与恢复。

## 逐方言预期值、元数据、错误链与阶段断言

1. **同进程身份、无遮蔽与双向映射探测（`identity-and-snapshot-before`，`category="probe"`，不计入业务数）**
   - 核验 `pg_a != pg_b`、MySQL `M` 会话上下文、无用户同名 `pg_typeof`、`10 -> 19 -> 10` 双向读写与哨兵 `E.t = [(1, 90)]`。
2. **PG 静态未限定与 `pg_catalog.pg_typeof`（`pg-typeof-{unqual_int4,unqual_null_int4,qual_int4,qual_null_int4}-{default,3.0,3.2}`，12 项 `category="business"`）**
   - 无论 `1::int4` 还是 `NULL::int4`，返回值恒非 `NULL`：文本输出 `"integer"`（原始十六进制 `696e7465676572`），二进制输出 `00000017`（OID `23` 大端 4 字节）。
   - `RowDescription`（含 `WHERE false` 零行与 `PQdescribePrepared`）7 项元数据恒为：`name="v"`, `oid=2206 (regtype)`, `size=4`, `mod=-1`, `format=0/1`, `table=0`, `attribute=0`。
3. **PG 准备语句 `1 -> NULL -> 2` 重绑（`pg-typeof-rebind-in{0,1}-out{0,1}-{default,3.0,3.2}`，12 项 `category="business"`）**
   - 参数 OID `23` 与结果 OID `2206` 严格区分；重绑 `NULL` 后仍输出非 `NULL` `"integer"` / `00000017`，且同连接角色/权限/设置、`public.t = [(1, 10)]`、`D.t = [(1, 10)]`、`E.t = [(1, 90)]` 无漂移。
4. **PG 边界错误与恢复（`pg-typeof-arity-42883-{default,3.0,3.2}`，3 项 `category="business"`）**
   - `SELECT pg_typeof() AS v` 在 Simple、Extended（`parse_prepare` 阶段）和显式事务中均返回 `PGRES_FATAL_ERROR`、`SQLSTATE = 42883`、`fields = []`、`rows = []`、`command = ""`；显式事务进入 `E`，后续查询报 `25P02`，`ROLLBACK` 后恢复 `I` 且合法 `pg_typeof(1::int4)` 成功。
   - `SELECT pg_typeof('bad'::int4) AS v` 返回 `22P02` 且无伪成功帧，`ROLLBACK` 后恢复成功。
5. **PG Raw Wire 独立协议验证（`pg-raw-wire-3.0-regtype-and-arity`、`pg-raw-wire-regtype-and-arity`，2 项 `category="business"`）**
   - `Parse + Describe('S') + Sync` 严格返回 `[1, t, T, Z('I')]`，`ParameterDescription = [23]`，`RowDescription` 为 `oid=2206, size=4, mod=-1`。
   - `Bind + Describe('P') + Execute + Sync` 对 `1`/`NULL`/`2` × 文本/二进制严格返回 `[2, T, D, C, Z('I')]`，`Describe('P')` 格式码匹配请求格式，`NULL` 二进制 `DataRow` 精确为 `00000017`。
   - `Parse('SELECT pg_typeof() AS v') + Sync` 严格返回 `[E, Z('I')]`（`C = 42883`，无 `T`/`D`）；显式事务内返回 `E` 与 `Z('E')`，`ROLLBACK` 返回 `Z('I')`；`Close('S') + Sync` 返回 `[3, Z('I')]`。
6. **MySQL 名称策略拒绝与恢复（`mysql-reject-pg-typeof-{int_arg,null_arg}`，2 项 `category="business"`）**
   - `COM_QUERY`、`COM_STMT_PREPARE`（常量参数与 `?` 参数化）及显式事务中均返回 `error_code = 1305`、`sqlstate = "42000"`，显式断言 `error_code != 1064`（非语法错误），`columns = []`、`rows = []`；实测本地与 MySQL 8.0.46 均在 `com_stmt_prepare` 阶段即拒绝。
   - 每次报错后 `SELECT 1 AS v`（`warnings = 0`）与 `D.t`/`E.t` 读取恢复正常，且 PG `A`/`B` 不受影响。
7. **跨入口双向交替（`interleave-round-1`、`interleave-round-2`，2 项 `category="business"`）**
   - `PG -> MySQL -> PG` 与 `MySQL -> PG -> MySQL` 交替混用常量与复用准备语句，`pg_a`/`pg_b` 保持 `regtype`/`00000017`/`"integer"`，MySQL 保持 `1305/42000` 与恢复正常，`D.t`/`E.t` 不变。
8. **独立连接清理校验（`cleanup-and-snapshot-after`，`category="cleanup"`，不计入业务数）**
   - 核验工作连接前后快照完全一致并关闭后，新建独立 `pg_verify` 与 `m_verify` 核验默认会话态、`public.t`/`D.t = [(1, 10)]`、`E.t = [(1, 90)]`、无遮蔽函数泄漏、PG `pg_typeof(NULL::int4)` 正常、MySQL `pg_typeof(1)` 仍报 `1305/42000` 且 `PING` 成功，随后标记全部 33 个业务场景清理已核验。
9. **双参考端真实重放与差分**
   - **PostgreSQL 18.4（`server_version_num = 180004`，隔离临时实例）**：双独立连接重放全部 4 组静态形态（含 `WHERE false`）、准备语句 `1 -> NULL -> 2` 4 种入/出格式重绑、`42883`/`25P02`/`22P02` 错误恢复与无遮蔽检查。本地与 PG 18.4 在全部值、7 项 `RowDescription` 字段（`field_deltas = {}`）、二进制 `00000017` 与全部 SQLSTATE 上**完全一致**。因参考版本为 `180004` 而非目标 `180006`，记为 `non_target_version_replayed`，`full_diff_and_cleanup_unique = 0`。
   - **MySQL 8.0.46（隔离临时实例）**：双独立连接 + 专用临时库 `pg20_ref_t19_*`（结束 `DROP DATABASE` 并查 `information_schema.schemata` 确认消失）重放 `pg_typeof(1)`、`pg_typeof(NULL)`、`pg_typeof(?)` 的 `COM_QUERY`、`COM_STMT_PREPARE` 与显式事务拒绝及恢复。本地与 MySQL 8.0.46 在错误码（`1305 != 1064`）、SQLSTATE（`42000`）与准备失败阶段（均为 `com_stmt_prepare`）上**完全一致**。

## 运行期实测证据（2026-12-30）

### 首次基线观测（补断言前）

- 槽位：`slot-1`（`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`）
- 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（`0.77s`）
- 发现：`task_id = "19-pg_typeof"` 与 `rust_task_id = "pg20_19_pg_typeof"` 不一致；未使用 `h.check`（`assertion_count = 0`）；未记录阶段事件（`stage_event_count = 0`）；把 `identity-and-snapshot-before` 与 `cleanup-and-snapshot-after` 混入 `business` 计数；未检查 PG 独立对端连接 `B`、双向 `public.t <-> D.t` 写读映射、无同名用户函数遮蔽、重绑 `NULL` 后同权限/表/值回查、准备对象复用与计划缓存区分、RawPgWire v3.0、MySQL 参数化 `pg_typeof(?)`、`25P02`/`22P02` 错误链与独立连接清理核验；未执行双端参考重放与差分（`ref_replayed_unique = 0`，`gaps = 2`）。
- 基线证据目录：`target/pg20-coexist-pg20_19_pg_typeof-86629_59931_1-1798648211410/`

### 补断言与双参考复验执行记录

- 代码基线：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）
- Cargo 共享槽位：`slot-1`
- 绝对路径 `CARGO_TARGET_DIR`：`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`
- `PG_LIBPQ_LIBRARY`：`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq_version = 180000`）
- 参考环境：本机隔离临时目录 `/tmp/pg20_ref_t19.XXXXXX` 启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46（测试退出由 `trap` 停服并删除临时目录，已核验无临时目录残留及无 DSN/口令/取消密钥等敏感字段落盘）
- 实际命令（同输入连续执行两轮）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_pg_typeof -- --exact --nocapture --test-threads=1
  ```
- 退出码：`0`（Run 1 与同输入重复复验 Run 2 均退出码 `0`）
- Rust 测试数：`1 passed; 0 failed; 0 ignored; 1366 filtered out`（Run 1 耗时 `1.18s`；Run 2 耗时 `0.98s`）

### 有效计数、清理与缺口汇总（交大计划 21 消费）

| 指标 | Run 1 实测值 | Run 2（复验）实测值 | 说明 |
| --- | --- | --- | --- |
| `passed` / `unique` / `raw_case_records` | `35` / `35` / `35` | `35` / `35` / `35` | `duplicate_case_ids = []`（33 业务 + 1 身份映射探测 + 1 独立清理校验） |
| 有效唯一业务场景数（`business_unique`） | `33` | `33` | 12 PG 静态 + 12 PG 重绑 + 3 PG 错误 + 2 RawPgWire + 2 MySQL 拒绝 + 2 跨入口交替 |
| 本地通过唯一业务数（`local_passed_unique`） | `33` | `33` | 全部 33 项本地跨方言断言通过 |
| 已重放双端参考唯一业务数（`reference_replayed_unique`） | `33` | `33` | PG 18.4 双连接 + MySQL 8.0.46 双连接重放与差分全部通过 |
| 非目标 PG 版本完整差分与清理数（`non_target_pg_diff_and_cleanup_unique`） | `33` | `33` | PG 18.4 + MySQL 8.0.46 零偏差差分及清理全通过 |
| 完整精确参考（PG 18.6 + MySQL 8）且清理通过数（`full_diff_and_cleanup_unique`） | `0` | `0` | 本机仅有 PG `180004`，缺失精确 PG `180006` |
| 阶段事件数（`stage_event_count`） | `35` | `35` | `events.jsonl` 共 70 行（35 stage + 35 case） |
| 实测断言数（`assertion_count`） | `3024` | `3024` | 由 `CoexistHarness.check` 真实累计 |
| 失败 / 超时 / 跳过 / 清理错误 | `0` / `0` / `0` / `0` | `0` / `0` / `0` / `0` | `failed = false`，`cleanup_errors = []` |
| 停服前资源归零期限与实测 | 期限 `5000ms` / 实测 `0ms` | 期限 `5000ms` / 实测 `0ms` | Run 1 `resource_counts = [0, 0, 1]`，Run 2 `[0, 0, 0]`，`running_workers/open_contexts/active_executing_queries = 0/0/0`，`copy_out_active_sessions = 0`，`table/query_guards = 0/0` |
| 停服后资源与双监听释放 | `[0, 0, 0]` / 双监听已关闭 | `[0, 0, 0]` / 双监听已关闭 | `pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 删除并查 `information_schema.schemata` 确认消失 |

### 缺口与范围外说明

1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：本机 Homebrew PostgreSQL 18 为 `18.4`（`180004`），已在 PG 18.4 与 MySQL 8.0.46 完成真实双端重放与零偏差差分；待提供 PostgreSQL `18.6`（`180006`）参考实例时用同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 33`。
2. PG 方言未暴露类似 MySQL `@@last_plan_from_cache` 的计划缓存命中计数器，因此脚本将命名准备语句对象复用与计划缓存直接命中显式区分记录，不混淆二者。
3. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不替代 RealTiKV 持久化验证（范围外）。

### 脱敏原始证据索引

- 补断言前首次基线运行：`target/pg20-coexist-pg20_19_pg_typeof-86629_59931_1-1798648211410/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 首次完整双端参考运行（Run 1）：`target/pg20-coexist-pg20_19_pg_typeof-90613_60565_1-1798648545300/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 同输入重复复验运行（Run 2）：`target/pg20-coexist-pg20_19_pg_typeof-91269_60637_1-1798648577671/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，验证重复执行自动分配新目录与独立库且清理错误为 `0`）
