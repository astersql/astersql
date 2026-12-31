# 任务 20：CONCAT 同名异义交错缓存（`pg20_coexist_concat`）

验证状态：已完成真实生产缺陷最小修复、本地双入口验收与 PG 18.4 / MySQL 8.0.46 四端参考差分及清理验收（保留 PG 18.6 精确版本缺口，绝不降级伪报）

## 基本信息与测试入口

- **任务编号**：任务 20（批次 2，能力项 `FUNC-SPLIT-NULL.concat_interleaved_cache`）
- **来源任务**：`.plans/2026-12-30-postgresql18-双方言验收补证/plan.md` 与原大计划 20（`.plans/2026-10-24-postgresql18-后续整体实施/20-双方言共存与共享行为验收.md` 路线图第 8 章“共享函数与同名异义隔离”）
- **基线源码 SHA**：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`；首批历史基线 `c84583fd558f6232fb400e19cfeb18aa0fe99a5c` 仅作回溯）
- **目标存储模式**：默认 `CreateAnalyzeSession` 测试存储（RealTiKV 实存储不在本轮范围）
- **Rust 集成测试入口**：`pkg/server/pg_client_integration_test.rs::pg20_coexist_concat`（Rust `task_id = "pg20_20_concat"`）
- **公共 Rust 探针**：`pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe`
- **共享双入口夹具**：`pkg/server/testdata/pg20_coexist_common.py`
- **Python 双入口验收脚本**：`pkg/server/testdata/pg20_coexist_20_concat.py`
- **新增与复用相邻 Rust 单元测试**：
  - 新增：`pkg/server/pg_query_test.rs::mysql_table_concat_prepared_and_plan_cache_isolation`（覆盖 MySQL 表列 `CONCAT` 直接执行、准备执行、`@@last_plan_from_cache` 冷→热命中及与 PG 同表交错隔离）
  - 复用既有：`pkg/server/pg_query_test.rs::pg_function_15`（PG `concat`/`pg_catalog.concat` 协议与零参 `42883` 契约）
- **核心代码路径核验**：`pkg/server/runtime.rs::ConcreteSessionDriver::open_ctx_with_dialect` → `run_session_worker` → `pkg/expression/builtin.rs`（PG `concat` 忽略 NULL 返回 `text` OID `25`/`-1`/`-1`，MySQL `builtinConcatSig` 遇 NULL 返回 SQL `NULL`）→ `pkg/session/runtime/control.rs::execute_protocol_statement`（MySQL 准备执行字段描述、TableDual 缓存跳过与表查询计划缓存标志）→ `pkg/session/runtime/source.rs`（`conditional_sources` 与 `mysql_conditional_projection_value`）→ `pkg/session/plan_cache_runtime.rs::dialect_plan_cache_key`
- **聚焦验证命令（领取 Cargo 共享槽位后执行）**：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::mysql_table_concat_prepared_and_plan_cache_isolation -- --exact --nocapture --test-threads=1
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg_function_15 -- --exact --nocapture --test-threads=1
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_concat -- --exact --nocapture --test-threads=1
  ```

## 本轮发现并修复的真实生产 Bug

- **首个失败现象（原基线脚本与补断言后脚本均稳定复现）**：
  - MySQL 连接 `M` 执行表查询准备语句 `SELECT CONCAT(CAST(v AS CHAR), CAST(? AS CHAR)) AS v FROM <D>.t WHERE id = ?` 时，`COM_STMT_PREPARE` 成功，但 `COM_STMT_EXECUTE` 返回：
    `error_code: 1054, sqlstate: "42S22", message: "build conditional projection: [planner:1054]Unknown column 'v' in 'expression'"`。
- **受影响调用链与根因**：
  - `pkg/session/runtime/query.rs:6280` 的 `is_mysql_function_projection` 与 `pkg/session/runtime/control.rs:2727,2856` 均已将 `"concat"` 纳入 MySQL 正式投影桥接路径；
  - `pkg/session/runtime/source.rs:2921-2936` 对命中 `is_mysql_function_projection` 的表达式调用 `mysql_conditional_projection_value(..., &conditional_sources, ...)`；
  - 但 `pkg/session/runtime/source.rs:2232-2246` 构造 `conditional_sources` 的函数白名单遗漏了 `"concat"`（仅包含 `"coalesce" | "nullif" | "ifnull" | "date_format" | "json_extract" | "soundex" | "tidb_version"`），导致带表列的 MySQL `CONCAT(...)` 收到空 `conditional_sources = Vec::new()`，在 `PlannerBuildSimpleExpr` 构造 `TableInfo { Columns: [] }` 时报 `Unknown column 'v'`。
- **最小局部修复与对应独立测试**：
  - 在 `pkg/session/runtime/source.rs:2241` 的匹配列表补充 `"concat"`（1 处最小改动）；
  - 在 `pkg/server/pg_query_test.rs` 末尾补充独立回归单测 `mysql_table_concat_prepared_and_plan_cache_isolation`（注：`astersql-session --lib` 单测目标因既有无关文件 `pkg/session/runtime/row_codec_test.rs:878` 编译失败暂不可直接编译，故未修改该无关文件并将回归单测落在可独立编译运行的 `pkg/server/pg_query_test.rs` 中，并已通过 `rustfmt --edition 2024 --config skip_children=true`）。

## 冻结输入

- **同进程双 listener 与三连接拓扑**：
  - PG 连接 `A`、`B`（独立物理连接，`dbname=D`，校验 `backend_pid` 互异，显式配置并回读 `READ COMMITTED` / `read committed`，初始事务态 `I`）；
  - MySQL 连接 `M`（同进程物理连接，`database=D`，显式配置并回读 `READ COMMITTED` / `READ-COMMITTED` 与 `autocommit = 1`）；
  - 采集完整会话上下文（`server_pid`、`pg_port`、`mysql_port`、`backend_pid`、`connection_id`、`git_sha`、`git_dirty`、角色、有效角色权限 `pg_has_role(..., 'USAGE'/'MEMBER')`、MySQL `SHOW GRANTS`、编码、时区、`search_path`、`sql_mode`、协议版本与隔离级别）。
- **唯一业务对象、哨兵与无遮蔽校验**：
  - 唯一库 `D`：`D.t (id INT PRIMARY KEY, v INT)` 初态 `[(1, 10)]`；哨兵库 `E`：`E.t` 初态 `[(1, 90)]`。
  - 双向读写证明：PG `A` `UPDATE public.t SET v = 20 WHERE id = 1` → MySQL `M` 观测 `D.t = [(1, 20)]` 且 `E.t = [(1, 90)]`；MySQL `M` `UPDATE D.t SET v = 10 WHERE id = 1` → PG `A`/`B` 观测 `public.t = [(1, 10)]` 且 `E.t = [(1, 90)]`，确认 `public.t == D.t` 且物理列 `table` OID > 0、`attribute` > 0。
  - 无同名用户对象遮蔽：PG 查 `pg_catalog.pg_proc JOIN pg_catalog.pg_namespace WHERE proname = 'concat' AND nspname <> 'pg_catalog'` 返回 0 行；MySQL 查 `information_schema.routines WHERE LOWER(ROUTINE_NAME) = 'concat'` 返回 0 行。
- **Group A — 标量 Simple / `COM_QUERY`（PG 覆盖 `default`/`3.0`/`3.2`）**：
  - 向量：`a_null_b`（`'a'::text, NULL::text, 'b'::text` vs `CAST('a'/'NULL'/'b' AS CHAR)`）、`all_null`（三参 `NULL::text` vs 三参 `CAST(NULL AS CHAR)`）、`xyz`（控制组）；
  - 另含 PG `pg_catalog.concat(...)` 显式限定调用及双端 `WHERE false` 零行元数据保真验证。
- **Group B — RawPgWire `3.0` 与 `3.2` 描述与 0 字节非 NULL `DataRow` 原始载荷**：
  - 标量 `SELECT concat($1::text, $2::text, $3::text) AS v` 与表查询 `SELECT concat(v::text, $1::text) AS v FROM public.t WHERE id = $2::int4` 的 `Parse`/`Describe('S')`/`Bind`/`Describe('P')`/`Execute`/`Close`/`Sync`；
  - 重点校验 `all_null` 在 `format=0` 与 `format=1` 下的原始 `DataRow` 帧为精确 6 字节 `000100000000`（`col_count=1`, `byte_len=0`，明确区别于 SQL `NULL` 的 `-1`）。
- **Group C — 零参错误边界与跨入口恢复**：
  - PG `SELECT concat() AS v` / `SELECT pg_catalog.concat() AS v`（Simple、Extended `PQprepare`、显式 `BEGIN` → `E` 态 → `ROLLBACK`）；
  - MySQL `SELECT CONCAT() AS v`（`COM_QUERY` 与 `COM_STMT_PREPARE`），错误后双方原连接与对端连接立即恢复。
- **Group D — 标量准备语句正反序交错重绑（`P->M->P` 正序、`M->P->M` 反序、`P->M->P` PG 二进制输出）**：
  - PG：`SELECT concat($1::text, $2::text, $3::text) AS v`（A/B 双连接交替执行，`result_format=0/1`）；
  - MySQL：`SELECT CONCAT(CAST(? AS CHAR), CAST(? AS CHAR), CAST(? AS CHAR)) AS v`（同 `stmt_id=1` 复用 12 次）；
  - 每次执行后即时记录 `stmt_id`/语句名、绑定参数、`prepared_object_reused`、`@@last_plan_from_cache` 与 `SHOW WARNINGS`。
- **Group E — 表查询准备语句正反序交错重绑与实际计划缓存命中（`P->M->P` 正序、`M->P->M` 反序、`P->M->P` PG 二进制输出）**：
  - 临时插入 `(id=2, v=NULL)` 至 `D.t`（在 `finally` 中删除并独立连接复核消失）；
  - PG：`SELECT concat(v::text, $1::text) AS v FROM public.t WHERE id = $2::int4`；
  - MySQL：`SELECT CONCAT(CAST(v AS CHAR), CAST(? AS CHAR)) AS v FROM <D>.t WHERE id = ?`（同 `stmt_id=2` 复用 16 次）；
  - 参数向量：`('_suf', 1)`、`(NULL, 1)`、`( '_suf', 2)`（列值 NULL + 非 NULL 参数）、`(NULL, 2)`（全 NULL），每次执行后即时采录 `@@last_plan_from_cache` 与 `SHOW WARNINGS`。

## 逐方言实测断言、缓存区分与四端差分结论

### PostgreSQL 侧（Local AsterSQL vs PG 18.4 `server_version_num = 180004`）

- 标量与表查询所有场景：`a_null_b` 得非 `NULL` `"ab"`、`all_null` 与表上 `(v=NULL, param=NULL)` 得非 `NULL` 0 字节空串 `""`、`xyz` 得 `"xyz"`、表上 `id=1` 得 `"10_suf"`/`"10"`、表上 `id=2 (v=NULL)` 得 `"_suf"`/`""`。
- `RowDescription` / libpq 7 字段在 Simple、`WHERE false`、`PQdescribePrepared`、`PQexecPrepared`（`format=0/1`）和 RawPgWire `3.0`/`3.2` 中**与 PG 18.4 零差异（`exact_match = true, deltas = {}`）**：`name="v", oid=25, size=-1, mod=-1, table=0, attribute=0, format=0|1`；`ParameterDescription` 严格为 `[25, 25, 25]`（标量）与 `[25, 23]`（表查询）；RawPgWire `all_null` 原始 `DataRow` 帧与 PG 18.4 逐字节一致（`000100000000`，`wire_field_len = 0`）。
- 零参 `SELECT concat() AS v` 返回 `42883`（`S=ERROR`, `V=ERROR`, `H`/`P` 非空, 无 `D`），显式事务进入 `E` 态期间 PG `B`（`I`）与 MySQL `M` 正常服务，`ROLLBACK` 后 `A` 回到 `I` 并恢复。

### MySQL 侧（Local AsterSQL vs MySQL 8.0.46）与计划缓存实测区分

- **值语义**：与 MySQL 8.0.46 完全一致：`a_null_b` / `all_null` / `(NULL, 1)` / `('_suf', 2)` / `(NULL, 2)` 全部严格返回 `SQL NULL (None)`；`xyz` 返回 `"xyz"`；`('_suf', 1)` 返回 `"10_suf"`；`WHERE false` 返回 0 行；零参 `SELECT CONCAT() AS v` 在 `COM_QUERY` 与 `COM_STMT_PREPARE` 均返回 `1582 / 42000` 并立即恢复。
- **准备对象复用 vs 实际计划缓存命中实测证据（绝不伪报命中）**：
  - **标量准备语句（`stmt_id = 1`，无 `FROM`）**：共 3 轮 12 次 `COM_STMT_EXECUTE` 均复用同一 `stmt_id = 1`（`prepared_object_reused = true` 计 11 次），因 AsterSQL/TiDB 对带参 `TableDual` 计划跳过物理计划缓存，每次如实返回 `@@last_plan_from_cache = "0"` 且 `SHOW WARNINGS` 含 `1105: skip prepared plan-cache: get a TableDual plan`（经 `abs_is_tidb_plan_cache_skip_warning` 校验无其他警告）。
  - **表查询准备语句（`stmt_id = 2`，`FROM <D>.t WHERE id = ?`）**：
    - 第 1 轮正序 `P->M->P`：`mysql_plan_cache_flags = ["0", "0", "1", "0"]`（`id1_suf` 首次冷执行 `"0"` → `id1_null_param` NULL 参数 `"0"` → **`id2_null_col_suf` 非 NULL 参数在 `v=NULL` 行上实测命中计划缓存 `"1"` 且仍正确返回 MySQL `SQL NULL`** → `id2_all_null` NULL 参数 `"0"`），`warnings = 0`；
    - 第 2 轮反序 `M->P->M`：`mysql_plan_cache_flags = ["0", "0", "1", "1", "0", "0", "1", "1"]`（全部 4 次非 NULL 参数执行命中计划缓存 `"1"`），`warnings = 0`；
    - 第 3 轮 PG 二进制输出 `P->M->P`：`mysql_plan_cache_flags = ["1", "0", "1", "0"]`（全部 2 次非 NULL 参数执行命中计划缓存 `"1"`），`warnings = 0`；
    - 跨 3 轮 `ColumnDefinition41` 签名 `[type_code=252, charset=46, decimals=31]` 恒定，零跨方言 NULL 污染。
- **如实记录的 AsterSQL/TiDB 与 MySQL 8.0.46 列元数据差异（不伪报相等）**：
  - 共享不变式完全一致：`catalog="def"`, `schema=""`, `table=""`, `org_table=""`, `name="v"`, `org_name=""`, `decimals=31`；
  - 差异明示在 `events.jsonl` 的 `deltas` 字段中：
    1. `COM_QUERY`：AsterSQL/TiDB 为 `type_code=252 (BLOB), charset=46 (utf8mb4_bin), length=67108860, flags=128/129` vs MySQL 8.0.46 `type_code=253 (VAR_STRING), charset=45 (utf8mb4_0900_ai_ci), length=8/0/12, flags=0`；
    2. `COM_STMT_EXECUTE`：AsterSQL/TiDB 为 `type_code=252 (BLOB), charset=46, length=67108860, flags=128/129` vs MySQL 8.0.46 `type_code=250 (MEDIUM_BLOB), charset=45, length=786384 (标量) / 262304 (表查询), flags=0`；
    3. 标量参数化 `COM_STMT_EXECUTE` 的 `TableDual` 计划缓存跳过提示（`local_warnings=1 [1105]` vs `ref_warnings=0`）；表查询准备语句双方均为 `warnings=0`。

## 运行期实测证据（2026-12-30）

### 验证执行记录

- **代码基线**：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）
- **Cargo 共享槽位与目录**：`slot-1`（`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`）；首次修复后试跑使用 `slot-4`（`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-4`），所有槽位锁退出均已释放
- **`PG_LIBPQ_LIBRARY`**：`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq_version = 180000`）
- **参考环境**：隔离临时目录 `/tmp/pg20_ref_t20.*` 启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46（`trap` 确保退出停服并删除临时目录，严禁打印/落盘 DSN 或口令）
- **实际执行命令与结果**：
  1. 修复前基线复现（无参考）：`env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_concat -- --exact --nocapture --test-threads=1`
     - 退出码 `101`，复现 `error_code: 1054, sqlstate: 42S22, build conditional projection: [planner:1054]Unknown column 'v' in 'expression'`（证据目录 `target/pg20-coexist-pg20_20_concat-92540_60810_1-1798648725982/`）。
  2. 补断言后、修复前双端参考运行（PG 18.4 + MySQL 8.0.46）：
     - 退出码 `101`，前 9 个唯一业务场景与 1959 项断言全部通过，精准复现同一表查询 `1054` 缺陷（证据目录 `target/pg20-coexist-pg20_20_concat-96602_61336_1-1798649155787/`）。
  3. 新增独立单元测试（沙盒内，`slot-1`）：`env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::mysql_table_concat_prepared_and_plan_cache_isolation -- --exact --nocapture --test-threads=1`
     - 退出码 `0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（`0.50s`）。
  4. 相邻既有 PG CONCAT 测试（`slot-1`）：`env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg_function_15 -- --exact --nocapture --test-threads=1`
     - 退出码 `0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（`0.64s`）。
  5. 相邻既有混合函数测试（`slot-1`，既有无关失败仅记录）：`env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_extended_test::pg_function_22 -- --exact --nocapture --test-threads=1`
     - 退出码 `101`，在 `pkg/server/pg_extended_test.rs:32310` 报 `SELECT CONCAT(?, 'b')` prepare 元数据 `(253, 128, 46, 4, 31) != (253, 0, 46, 8, 31)`，与本次 `source.rs:2241` 修改无关。
  6. 任务 20 最终双端参考运行（连续两次同输入复验，`slot-1`，PG 18.4 + MySQL 8.0.46）：`env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_concat -- --exact --nocapture --test-threads=1`
     - 第 1 次：退出码 `0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（`1.26s`）；
     - 第 2 次（重复复验）：退出码 `0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（`0.94s`）。

### 有效计数、清理与缺口汇总（交大计划 21 消费）

| 指标 | 最终运行 1 | 最终运行 2（同输入重复复验） | 说明 |
| --- | --- | --- | --- |
| `passed` / `unique` / `raw_case_records` | `16` / `16` / `16` | `16` / `16` / `16` | `duplicate_case_ids = []`（12 业务 + 3 探测/参考 + 1 清理） |
| 有效唯一业务场景数（`business_unique`） | `12` | `12` | Group A(3) + Group B(2) + Group C(1) + Group D(3) + Group E(3) |
| 本地通过唯一业务数（`local_passed_unique`） | `12` | `12` | 全部 12 项本地双入口与计划缓存隔离断言通过 |
| 已重放双端参考唯一业务数（`reference_replayed_unique`） | `12` | `12` | PG 18.4 + MySQL 8.0.46 真实双端协议重放全部通过 |
| 非目标 PG 版本参考且清理通过数（`non_target_pg_diff_and_cleanup_unique`） | `12` | `12` | PG `180004` + MySQL `8.0.46` + 独立连接清理验证 |
| 完整精确参考（PG 18.6 + MySQL 8）且清理通过数（`full_diff_and_cleanup_unique`） | `0` | `0` | 本机仅有 PG `180004`，缺失精确 PG `180006` |
| 阶段事件数（`stage_event_count`） | `12` | `12` | `events.jsonl` 共 28 行（12 stage + 16 case），脱敏审计通过 |
| 实测断言数（`assertion_count`） | `2809` | `2809` | 由 `CoexistHarness.check` 真实累计 |
| 失败 / 超时 / 跳过 / 清理错误 | `0` / `0` / `0` / `0` | `0` / `0` / `0` / `0` | `failed = false`，`cleanup_errors = []` |
| 停服前资源归零期限与实测 | 期限 `5000ms` / 实测 `0ms` | 期限 `5000ms` / 实测 `0ms` | `running_workers=0`, `open_contexts=0`, `active_executing_queries=0`, `copy_out_active_sessions=0`, `table/query_guards=0/0` |
| 停服后资源与双监听释放 | `[0, 0, 0]` / 双监听已关闭 | `[0, 0, 0]` / 双监听已关闭 | `pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 删除并查 `information_schema.schemata` 确认消失 |

### 缺口与既有无关项

1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：本机 Homebrew PostgreSQL 18 为 `18.4`（`180004`），已在 PG 18.4 与 MySQL 8.0.46 完成全部四端差分重放；提供 PostgreSQL `18.6`（`180006`）参考实例后以同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 12`。
2. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不替代 RealTiKV 持久化验证（范围外）。
3. 既有无关项记录（未越界修改）：`astersql-session --lib` 单测目标因 `pkg/session/runtime/row_codec_test.rs:878` 报 `ConcreteRecordSet` 未实现 `Debug`；`pg_extended_test::pg_function_22` 在 `pkg/server/pg_extended_test.rs:32310` 报 `CONCAT(?, 'b')` prepare 元数据预期差异。

### 脱敏原始证据索引

- 修复前基线复现（无参考）：`target/pg20-coexist-pg20_20_concat-92540_60810_1-1798648725982/`
- 补断言后、修复前双端参考复现（1959 断言通过，精准定位 `source.rs:2241`）：`target/pg20-coexist-pg20_20_concat-96602_61336_1-1798649155787/`
- 修复后首次完整双端参考试跑（`slot-4`）：`target/pg20-coexist-pg20_20_concat-98542_61630_1-1798649436598/`
- 最终验证运行 1（`slot-1`，PG 18.4 + MySQL 8.0.46）：`target/pg20-coexist-pg20_20_concat-1082_61924_1-1798649693393/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 最终验证运行 2（`slot-1`，同输入重复复验，PG 18.4 + MySQL 8.0.46）：`target/pg20-coexist-pg20_20_concat-1157_61943_1-1798649695128/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，验证新目录、新库对象与 0 清理错误）
