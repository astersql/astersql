# 任务 16：ABS 最小整数溢出恢复（`pg20_coexist_abs_overflow`）

验证状态：已完成本地与 PG 18.4 / MySQL 8.0.46 四端参考差分、Parse/Describe/Bind/Execute 错误阶段探测、显式事务恢复与清理验收（保留 PG 18.6 精确版本缺口，绝不降级伪报）

## 测试入口与产物

- Rust 集成测试入口：`pkg/server/pg_client_integration_test.rs::pg20_coexist_abs_overflow`（Rust `task_id = "pg20_16_abs_overflow"`）
- 关联既有协议契约测试：`pkg/server/pg_query_test.rs::pg_function_01`（调用 `signed_abs_protocol_contract`，覆盖 `pg_catalog.abs((-2147483648)::int4)` 与 `pg_catalog.abs((-9223372036854775808)::int8)` 的 `22003` 溢出与恢复）
- 公共 Rust 探针：`pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe`
- 共享双入口夹具与 ABS 共用描述比较辅助：`pkg/server/testdata/pg20_coexist_common.py`（复用任务 13 交接的 ABS 共用接口）
- Python 双入口验收脚本：`pkg/server/testdata/pg20_coexist_16_abs_overflow.py`
- 计划来源：`.plans/2026-12-30-postgresql18-双方言验收补证/plan.md` 与 `16-ABS最小整数溢出恢复.md`
- 聚焦验证命令（领取 Cargo 共享槽位后执行）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_overflow -- --exact --nocapture --test-threads=1
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg_function_01 -- --exact --nocapture --test-threads=1
  ```

## 冻结输入

- 同 Server 双入口实例：同一 `Server` 同时暴露 PostgreSQL 与 MySQL 临时 TCP listener，共享 `Domain`（存储模式：`CreateAnalyzeSession` 测试存储，不冒充 RealTiKV）；运行期采集 `server_pid`、`pg_port`、`mysql_port`、`pg_backend_pid`、`mysql_connection_id`、`git_sha`、`git_dirty`、编码、时区、`search_path`、`sql_mode`、协议与实际隔离级别。
- 业务库与哨兵库：沿用 Rust 探针创建的唯一库 `D`（`public.t` ↔ MySQL `D.t`，初态 `[(1, 10)]`）与哨兵库 `E`（`E.t`，初态 `[(1, 90)]`）；双方配置并回读 `READ COMMITTED` 与 MySQL `autocommit=1`。
- PG SQL 与协议变体（双写法 × 常量/参数 × 文本/二进制 × 自动提交/显式事务）：
  - 协议模式：`h.protocol_modes()`（libpq 18.0 `default` / `3.0` / `3.2`）以及原始 `RawPgWire` `3.0` / `3.2`。
  - 常量折叠溢出：`SELECT abs((-9223372036854775808)::int8) AS v` 与 `SELECT pg_catalog.abs(CAST((-9223372036854775808) AS bigint)) AS v`（Simple Q、Extended `PQprepare`/`PQdescribePrepared`/`PQexecPrepared`、显式 `BEGIN`、`RawPgWire` 分步 `Parse` / `Describe` / `Bind+Execute`）。
  - 参数执行溢出：`SELECT abs($1::int8) AS v` 与 `SELECT pg_catalog.abs(CAST($1 AS bigint)) AS v`，参数 OID `20`（`int8`），分别以文本 `"-9223372036854775808"`（`format=0`）和 8 字节大端二进制 `struct.pack("!q", -9223372036854775808)`（`format=1`）执行 `PQexecParams`、`PQexecPrepared`（自动提交与显式 `BEGIN`）及 `RawPgWire`。
  - 正常边界、空值、零行与 `int4` 对照：PG `int4`（`23/4/-1`）与 `int8`（`20/8/-1`）的 `-7`、`MAX`、`-MAX`、`NULL`、`WHERE 1=0`，以及 `SELECT pg_catalog.abs(CAST((-2147483648) AS integer)) AS v` 补充溢出恢复。
- MySQL SQL 与协议变体：
  - 常量溢出（`COM_QUERY`）：`SELECT ABS(CAST(-9223372036854775808 AS SIGNED)) AS v`（自动提交与显式 `BEGIN`/`ROLLBACK`）。
  - 准备语句溢出（`COM_STMT_PREPARE` / `COM_STMT_EXECUTE`）：`SELECT ABS(CAST(? AS SIGNED)) AS v`，绑定 `(MYSQL_TYPE_LONGLONG, -9223372036854775808)`（自动提交与显式 `BEGIN`/`ROLLBACK`），恢复时复用同一 `stmt_id` 重绑 `-7`。
  - 正常边界、空值与零行对照：`SELECT ABS(CAST(-7 | 9223372036854775807 | -9223372036854775807 | NULL AS SIGNED)) AS v` 与 `WHERE 1=0`（普通与准备路径）。
- 交错与跨入口隔离顺序：
  - `P → M → P`（`abs_overflow_P_M_P_{default,3.0,3.2}`）：PG 溢出（含显式 `BEGIN` 进入 `E` 且后续语句报 `25P02`）期间，MySQL `M` 通过 `COM_QUERY` 与 `COM_STMT_EXECUTE` 执行 `-7` 得 `7`；PG `ROLLBACK` 回 `I` 后重绑 `-7` 得 `7`。
  - 反向 `M → P → M`（`abs_overflow_M_P_M_{default,3.0,3.2}`）：MySQL 溢出（`COM_QUERY` 与 `COM_STMT_EXECUTE`，自动提交与显式 `BEGIN`）期间，PG 执行 `int4` / `int8` `-7` 得 `7`；MySQL 保持 `SERVER_STATUS_IN_TRANS` 并在 `ROLLBACK` 后重绑 `-7` 得 `7`。
  - 空值/零行/边界描述（`abs_overflow_null_zero_desc_{default,3.0,3.2}`）：复核 `int4`（`23/4/-1`）、`int8`（`20/8/-1`）、MySQL `SIGNED`（`type_code=8`，无 `UNSIGNED`）在正常、NULL、`WHERE 1=0` 与 `int4` 最小溢出场景下的描述保留。

## 逐方言实测断言与四端差分结论

### PostgreSQL 侧（Local AsterSQL vs PG 18.4 `server_version_num = 180004`）

- **错误阶段精确匹配**：
  - 常量折叠（`unqualified` 与 `pg_catalog_cast`）：Simple Q 直接返回 `22003` 且 `fields=[]`、`rows=[]`、事务态保持 `I`；Extended `PQprepare` / `PQdescribePrepared` 成功返回 `20/8/-1`，首个错误精确发生在 `Execute`（`first_error_stage = "execute"`），与 PG 18.4 实测一致。
  - `RawPgWire` `3.0` 与 `3.2` 分步实测：`[Parse, Sync]` → `[1, Z('I')]`、`[Describe('S'), Sync]` → `[t, T(20/8/-1), Z('I')]`、`[Bind, Execute, Sync]` → `[2, E('22003'), Z('I')]`（`BindComplete` 先于 `ErrorResponse`，无 `T`/`D` 帧，精确确认首错阶段为 `execute`）。
  - 参数执行（文本 `format=0` 与二进制 `format=1`）：`Parse`+`Describe('S')` 返回 `ParameterDescription=[20]`、`RowDescription` `20/8/-1`；`Bind` 发送 `BindComplete`（`2`），首个错误精确发生在 `Execute`（`first_error_stage = "execute"`，`22003`，无 `T`/`D` 帧）。
- **显式事务恢复**：
  - `BEGIN`（`T`）→ 最小 `int8` 溢出 `22003` → 事务态转 `E` → `RawPgWire` 独立 `Sync` 严格返回 `[(Z, 'E')]`（维持 `E` 不回 `I`）→ 后续合法查询报 `25P02` 且保持 `E` → 期间 MySQL 正常得 `7` → `ROLLBACK` 回到 `I` → 原连接及同一 prepared statement 重绑 `-7`（文本与二进制）恢复得 `7`。
- **7 项线级字段严格一致**：
  - `int4`（`name="v"`, `oid=23`, `size=4`, `mod=-1`, `format=0|1`, `table=0`, `attribute=0`）与 `int8`（`name="v"`, `oid=20`, `size=8`, `mod=-1`, `format=0|1`, `table=0`, `attribute=0`）在描述、恢复、NULL、零行全部与 PG 18.4 严格一致（`exact_field_match = true`, `metadata_deltas = {}`）。

### MySQL 侧（Local AsterSQL vs MySQL 8.0.46）

- **溢出与事务行为一致**：
  - `COM_QUERY` 与 `COM_STMT_EXECUTE` 对 `-9223372036854775808` 均返回 `error_code = 1690`、`sqlstate = "22003"`、`rows = []`。
  - 显式 `BEGIN` 中发生溢出后不中止事务，`SERVER_STATUS_IN_TRANS`（`0x0001`）保持有效（两端一致），`ROLLBACK` 清除 `0x0001`，原连接与同一 `stmt_id` 重绑 `-7` 立即恢复得 `[["7"]]`。
  - 恢复、边界、NULL 与 `WHERE 1=0` 的核心 `ColumnDefinition41` 字段与 MySQL 8.0.46 完全一致：`catalog="def"`, `schema=""`, `table=""`, `org_table=""`, `name="v"`, `org_name=""`, `type_code=8`（`MYSQL_TYPE_LONGLONG`）, `(flags & MYSQL_UNSIGNED_FLAG) == 0`, `(flags & MYSQL_BINARY_FLAG) != 0`, `charset=63`, `decimals=0`。
- **如实记录的 AsterSQL/TiDB 与 MySQL 8.0.46 实测差异（绝不伪报相等）**：
  1. **溢出错误线级帧序**：AsterSQL 在发送 `ColumnDefinition41` 之前即返回 `ERR 1690/22003`（`error_wire_phase = "before_columns"`, `columns = []`, `rows = []`）；MySQL 8.0.46 先发送 1 列 `ColumnDefinition41`（`type_code=8, flags=129, length=21`），再在行求值阶段返回 `ERR 1690/22003`（`error_wire_phase = "after_columns_during_row_eval"`, `rows = []`）。两端均保证零数据行。
  2. **出错后 `SHOW WARNINGS`**：MySQL 8.0.46 在 `1690` 错误后通过 `SHOW WARNINGS` 返回 `[["Error", "1690", "BIGINT value is out of range in ..."]]`；AsterSQL 返回 `[]`（均在 `events.jsonl` 的 `error_show_warnings_delta` 中如实记录）。
  3. **列定义与准备计划缓存告警差异**（与任务 13–14 一致）：显示长度 `length` 为 `22` vs `21`；`COM_STMT_EXECUTE` 恢复列 `flags` 为 `129`（`NOT_NULL|BINARY`）vs `128`（`BINARY`），且 AsterSQL 对无 `FROM` 准备语句输出 1 条 `Warning 1105: skip prepared plan-cache: get a TableDual plan`（`local_warnings = 1` vs `ref_warnings = 0`，经 `SHOW WARNINGS` 核实零数据/类型/溢出告警）。

## 运行期实测证据（2026-12-30）

### 验证执行记录

- 代码基线：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）
- Cargo 共享槽位：`slot-1`
- 绝对路径 `CARGO_TARGET_DIR`：`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`
- `PG_LIBPQ_LIBRARY`：`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq_version = 180000`）
- 参考环境：本机隔离临时目录 `/tmp/pg20_ref_t16.*` 启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46（测试后经 `trap` 停服并删除临时目录，核实 `/tmp/pg20_ref_t16.*` 无残留，且脱敏检查确认 `summary.json`/`events.jsonl`/`cleanup_report.json` 零 DSN/口令泄漏）
- 实际命令与结果：
  1. 改动前基线观测（无参考，槽位 `slot-1`）：
     `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_overflow -- --exact --nocapture --test-threads=1`
     - 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（耗时 `1.91s`；暴露旧脚本 `assertions = 0`、`ref_replayed_unique = 0`、probe/cleanup 混入 business）
  2. 补齐断言与四端差分后首次完整运行（PG 18.4 + MySQL 8.0.46，槽位 `slot-1`）：
     `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_overflow -- --exact --nocapture --test-threads=1`
     - 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（测试耗时 `1.42s`）
  3. 关联协议契约测试（槽位 `slot-1`）：
     `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg_function_01 -- --exact --nocapture --test-threads=1`
     - 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（耗时 `0.82s`）
  4. 同输入重复复验运行（PG 18.4 + MySQL 8.0.46，槽位 `slot-1`）：
     `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_overflow -- --exact --nocapture --test-threads=1`
     - 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（测试耗时 `1.14s`）

### 有效计数、清理与缺口汇总（交大计划 21 消费）

| 指标 | 首次完整运行 | 同输入重复复验 | 说明 |
| --- | --- | --- | --- |
| `passed` / `unique` / `raw_case_records` | `13` / `13` / `13` | `13` / `13` / `13` | `duplicate_case_ids = []`（9 业务 + 3 探测 + 1 清理） |
| 有效唯一业务场景数（`business_unique`） | `9` | `9` | `{P_M_P, M_P_M, null_zero_desc} × {default, 3.0, 3.2}` |
| 本地通过唯一业务数（`local_passed_unique`） | `9` | `9` | 全部 9 项本地双入口溢出、恢复与隔离断言通过 |
| 已重放双端参考唯一业务数（`reference_replayed_unique`） | `9` | `9` | PG 18.4 + MySQL 8.0.46 真实双端协议重放全部通过 |
| 非目标 PG 版本参考且清理通过数（`non_target_pg_diff_and_cleanup_unique`） | `9` | `9` | PG `180004` + MySQL `8.0.46` + 独立清理验证 |
| 完整精确参考（PG 18.6 + MySQL 8）且清理通过数（`full_diff_and_cleanup_unique`） | `0` | `0` | 本机缺失 PG `180006` 精确参考实例，绝不降级伪报 |
| 阶段事件数（`stage_event_count`） | `15` | `15` | `events.jsonl` 共 28 行（15 stage + 13 case），脱敏检查 0 泄漏 |
| 实测断言数（`assertion_count`） | `6162` | `6162` | 由 `CoexistHarness.check` 与 ABS 共用比较函数真实累计 |
| 失败 / 超时 / 跳过 / 清理错误 | `0` / `0` / `0` / `0` | `0` / `0` / `0` / `0` | `failed = false`，`cleanup_errors = []` |
| 停服前资源归零期限与实测 | `5000ms` / `1ms` | `5000ms` / `0ms` | `running_workers=0`, `open_contexts=0`, `active_executing_queries=0`, `copy_out_active_sessions=0`, `table/query_guards=0/0`；首次 `resource_counts=[0,0,0]`，复验 `[0,0,2]`（待 join 瞬态） |
| 停服后资源与双监听释放 | `[0, 0, 0]` / 双监听已关闭 | `[0, 0, 0]` / 双监听已关闭 | `pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 删除并查 `information_schema.schemata` 确认消失 |

### 缺口

1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：本机 Homebrew PostgreSQL 18 为 `18.4`（`180004`），已在 PG 18.4 与 MySQL 8.0.46 完成全部四端差分重放与错误阶段探测；待提供 PostgreSQL `18.6`（`180006`）参考实例时用同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 9`。
2. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不替代 RealTiKV 持久化验证（范围外）。
3. 提交状态说明：`pkg/server/testdata/pg20_coexist_16_abs_overflow.py` 与 `docs/rust/pg20-coexist/16-abs_overflow.md` 在本任务开始前即为工作区未跟踪文件（`??`），按 `plan.md` 不可将开始前的未跟踪脚本或说明整份误提交，当前保留在工作区供统一收尾/回归处理。

### 脱敏原始证据索引

- 改动前基线观测（无参考）：`target/pg20-coexist-pg20_16_abs_overflow-98273_61605_1-1798649410041/`
- 首次完整双端参考运行：`target/pg20-coexist-pg20_16_abs_overflow-2067_62070_1-1798649770399/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 同输入重复复验运行：`target/pg20-coexist-pg20_16_abs_overflow-2876_62326_1-1798649820068/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，验证新证据目录、新库对象、0 清理错误与脱敏合规）
