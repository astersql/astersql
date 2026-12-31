# 任务 15：ABS 整数边界与域差异（`pg20_coexist_abs_bounds`）

验证状态：已完成本地与 PG 18.4 / MySQL 8.0.46 四端参考差分、线级二进制整数边界载荷、跨方言域差异、分阶段溢出与清理验收（保留 PG 18.6 精确版本缺口，绝不降级伪报）

## 测试入口与产物

- Rust 集成测试入口：`pkg/server/pg_client_integration_test.rs::pg20_coexist_abs_bounds`（Rust `task_id = "pg20_15_abs_bounds"`）
- 关联既有协议契约测试：`pkg/server/pg_query_test.rs::pg_function_01`（调用 `signed_abs_protocol_contract`）
- 公共 Rust 探针：`pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe`
- 共享双入口夹具与 ABS 共用描述比较辅助：`pkg/server/testdata/pg20_coexist_common.py`（复用任务 13 交接的 ABS 共用接口）
- Python 双入口验收脚本：`pkg/server/testdata/pg20_coexist_15_abs_bounds.py`
- 计划来源：`.plans/2026-12-30-postgresql18-双方言验收补证/plan.md` 与 `15-ABS整数边界与域差异.md`
- 聚焦验证命令（领取 Cargo 共享槽位后执行）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_bounds -- --exact --nocapture --test-threads=1
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg_function_01 -- --exact --nocapture --test-threads=1
  ```

## 冻结输入

- 同 Server 双入口实例：同一 `Server` 同时暴露 PostgreSQL 与 MySQL 临时 TCP listener，共享 `Domain`（存储模式：`CreateAnalyzeSession` 测试存储，不冒充 RealTiKV）；运行期采集 `server_pid`、`pg_port`、`mysql_port`、`pg_backend_pid`、`mysql_connection_id`、`git_sha`、`git_dirty`、编码、时区、`search_path`、`sql_mode`、协议与实际隔离级别。
- 精确整数边界输入（全程十进制整数与网络/小端字节序原始载荷，不经 IEEE-754 浮点转换，显式断言不出现 $2^{53} = 9007199254740992$ 舍入值）：
  - PG `int4`：`+2147483647`、`-2147483647` → `"2147483647"`（大端 `!i`：`7fffffff`）；
  - PG `int8`：`+9223372036854775807`、`-9223372036854775807` → `"9223372036854775807"`（`7fffffffffffffff`）；`+9007199254740993`、`-9007199254740993`（$\pm(2^{53}+1)$）→ `"9007199254740993"`（`0020000000000001`）；`-2147483648` → `"2147483648"`（`0000000080000000`，证明 PG `int8` 域内合法）；
  - MySQL `CAST(... AS SIGNED)`：覆盖全部 7 个合法值（`±2147483647`、`-2147483648`、`±9223372036854775807`、`±9007199254740993`），覆盖普通 `COM_QUERY` 与准备 `COM_STMT_PREPARE`/`COM_STMT_EXECUTE`（`MYSQL_TYPE_LONGLONG`，并对 `-2147483648` 额外覆盖 `MYSQL_TYPE_LONG` 32 位绑定）。
- 跨方言域差异与分阶段溢出输入：
  - `-2147483648`（`int4` 最小值）：
    - PG `int4` 常量 CAST（`SELECT abs((-2147483648)::int4) AS v` 与 `SELECT pg_catalog.abs(CAST((-2147483648) AS integer)) AS v`，覆盖 Simple 与 `PQprepare`/`PQexecPrepared`）及绑定参数（text `"-2147483648"` 与 binary `struct.pack("!i", -2147483648)`，覆盖 `PQexecParams`、`PQexecPrepared` 及 RawPgWire `3.0`/`3.2`）均须返回 `22003` 且无字段/行；
    - PG `int8` 常量 CAST 与绑定参数（text/binary `!q`）均须成功返回 `"2147483648"`（防止 `int4` 被错误扩宽，同时确认 `int8` 域语义）；
    - MySQL `SIGNED` 常量与准备绑定（`MYSQL_TYPE_LONGLONG` 与 `MYSQL_TYPE_LONG`）均须成功返回 `"2147483648"`。
  - `-9223372036854775808`（`int8` 最小值交叉检查，与任务 16 恢复链按输入去重）：
    - PG `int8` 常量与绑定（text/binary）→ `22003`，零字段/零行；
    - MySQL `SIGNED` 常量（`COM_QUERY`）与准备（`COM_STMT_EXECUTE`）→ `1690 / 22003`，零数据行。
- 交错顺序、描述保留与错误恢复：
  - `P → M → P`（`abs_bounds_exact_P_M_P_{default,3.0,3.2}`）与反序 `M → P → M`（`abs_bounds_exact_M_P_M_{default,3.0,3.2}`），包含 NULL 与 `WHERE 1=0` 零行描述保留；
  - 域差异、分阶段与恢复（`abs_bounds_domain_diff_and_recovery_{default,3.0,3.2}`）：覆盖同准备语句溢出后重绑合法边界值（`-2147483647` / `-9007199254740993`）、事务外立即恢复、以及 PG `BEGIN → int4 溢出(22003) → 状态 E → 后续拒绝(25P02)` 期间 MySQL 仍可正常计算 `ABS(CAST(-2147483648 AS SIGNED)) = 2147483648`、PG `ROLLBACK → 状态 I → 合法 ABS(-19) = 19` 恢复。
- 副作用哨兵：初末核验 `public.t`、`{db_d}.t = [(1, 10)]`、`{db_e}.t = [(1, 90)]`、`information_schema.tables` 目录映射与会话快照，收尾新建独立 PG 与 MySQL 连接复核。

## 逐方言实测断言与四端差分结论

### PostgreSQL 侧（Local AsterSQL vs PG 18.4 `server_version_num = 180004`）

- 全部 7 项 `RowDescription` 字段在普通查询、`PQdescribePrepared`、`PQexecParams`、`PQexecPrepared`、`WHERE 1=0` 及 RawPgWire（`3.0`/`3.2`）上与 PG 18.4 严格一致（`exact_field_match = true`, `metadata_deltas = {}`）：
  - `int4` / `integer`：`name="v"`, `oid=23`, `size=4`, `mod=-1`, `format=0|1`, `table=0`, `attribute=0`，`ParameterDescription=[23]`；
  - `int8` / `bigint`：`name="v"`, `oid=20`, `size=8`, `mod=-1`, `format=0|1`, `table=0`, `attribute=0`，`ParameterDescription=[20]`。
- RawPgWire（`3.0` 与 `3.2`）二进制边界载荷实测：
  - `int4` `±2147483647` → `7fffffff`；
  - `int8` `±9007199254740993` → `0020000000000001`（零 float53 舍入）；
  - `int8` `-2147483648` → `0000000080000000`（`+2147483648`）；
  - `int8` `-9223372036854775807` → `7fffffffffffffff`。
- 分阶段溢出实测（Local AsterSQL 与 PG 18.4 完全一致）：
  - 常量显式 CAST 经 `PQprepare`/`PQexecPrepared` 时，两端均在 `PQprepare` 阶段返回 `PGRES_COMMAND_OK`、在 `PQexecPrepared` 阶段返回 `22003`（`extended_const_stage = "execute_const_fold"`），且无字段/行输出；
  - 绑定参数经 RawPgWire（text 与 binary，`unqualified` 与 `pg_catalog_cast`）时，`Parse`+`Describe('S')` 返回完整参数与列描述，`Bind`+`Flush` 返回 `BindComplete`（`b'2'`），`Execute`+`Sync` 仅返回 `[ErrorResponse(C=22003), ReadyForQuery('I')]`（无 `T`/`D`），随后同连接 Simple 查询立即恢复；
  - 事务内 `BEGIN → 22003 → E → 25P02 → ROLLBACK → I → 恢复` 与 PG 18.4 行为一致。

### MySQL 侧（Local AsterSQL vs MySQL 8.0.46）

- 全部 7 个合法边界值（含 `-2147483648 → "2147483648"` 与 `±9007199254740993 → "9007199254740993"`）在 `COM_QUERY` 与 `COM_STMT_EXECUTE`（含 `-2147483648` 的 `MYSQL_TYPE_LONGLONG` 与 `MYSQL_TYPE_LONG` 绑定）均返回精确值，核心列定义与 MySQL 8.0.46 一致：`catalog="def"`, `schema=""`, `table=""`, `org_table=""`, `name="v"`, `org_name=""`, `type_code=8`（`MYSQL_TYPE_LONGLONG`）, `(flags & MYSQL_UNSIGNED_FLAG) == 0`（有符号）, `(flags & MYSQL_BINARY_FLAG) != 0`（`0x80`）, `charset=63`, `decimals=0`。
- MySQL 二进制线级载荷与 MySQL 8.0.46 逐字节一致：
  - `±2147483647`：`0000ffffff7f00000000`；
  - `-2147483648`（`LONGLONG` 与 `LONG` 绑定）：`00000000008000000000`；
  - `±9007199254740993`：`00000100000000002000`（精确 $2^{53}+1$）；
  - `±9223372036854775807`：`0000ffffffffffffff7f`。
- 如实记录的 AsterSQL/TiDB 与 MySQL 8.0.46 实测差异（绝不隐藏或伪报相等）：
  1. 显示长度 `length`：`22`（AsterSQL/TiDB）vs `21`（MySQL 8.0.46），已在 `events.jsonl` 的 `metadata_deltas` 透明记录。
  2. `COM_STMT_EXECUTE` 标志位与计划缓存告警：AsterSQL/TiDB 对非空参数返回 `flags=129`（`NOT_NULL|BINARY`）且因 Go TiDB `PhysicalTableDual` 计划缓存策略产出 1 条 `Warning 1105: skip prepared plan-cache: get a TableDual plan`（经 `SHOW WARNINGS` 逐行核对确认零数据/溢出告警）；MySQL 8.0.46 为 `flags=128`（`BINARY`）与 `warnings=0`；普通 `COM_QUERY` 两端均为 `warnings=0`、`SHOW WARNINGS=[]`。
  3. `INT8_MIN`（`-9223372036854775808`）溢出帧序：两端均返回 `error_code=1690`、`sqlstate="22003"`、严格 `0` 行数据并立即恢复；AsterSQL/TiDB 在 `ColumnDefinition41` 之前报错（`before_column_def_zero_rows`，`column_count=0`），而 MySQL 8.0.46 先下发 1 列 `ColumnDefinition41`（`type_code=8` 有符号）再在首行求值前下发 `ERR 1690/22003`（`after_column_def_zero_rows`，`column_count=1`, `row_count=0`）。

## 运行期实测证据（2026-12-30）

### 验证执行记录

- 代码基线：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）
- `PG_LIBPQ_LIBRARY`：`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq_version = 180000`）
- 参考环境：本机隔离临时目录 `/tmp/pg20_ref_t15.*` 启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46（测试后经 `trap` 停服并删除临时目录，无 DSN/口令落盘）
- 实际命令、槽位与结果：
  1. 改动前基线观测（无参考，槽位 `slot-2`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-2`）：
     `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_bounds -- --exact --nocapture --test-threads=1`
     - 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（耗时 `1.20s`，暴露旧脚本 `assertions=0`、`ref_replayed_unique=0`、未测 PG `int8` 绑定 `-2147483648`、缺少 `M→P→M` 反序交错与 NULL/零行描述保留、probe/cleanup 混入 business）
  2. 补齐断言与四端差分后首次通过运行（PG 18.4 + MySQL 8.0.46，槽位 `slot-2`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-2`）：
     `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_bounds -- --exact --nocapture --test-threads=1`
     - 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（测试耗时 `1.48s`）
  3. 关联协议契约测试（槽位 `slot-2`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-2`）：
     `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg_function_01 -- --exact --nocapture --test-threads=1`
     - 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（耗时 `0.85s`）
  4. 同输入重复复验运行（PG 18.4 + MySQL 8.0.46，槽位 `slot-2`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-2`）：
     `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_bounds -- --exact --nocapture --test-threads=1`
     - 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（测试耗时 `1.56s`）

### 有效计数、清理与缺口汇总（交大计划 21 消费）

| 指标 | 首次完整运行 | 同输入重复复验 | 说明 |
| --- | --- | --- | --- |
| `passed` / `unique` / `raw_case_records` | `14` / `14` / `14` | `14` / `14` / `14` | `duplicate_case_ids = []`（9 业务 + 4 探测 + 1 清理） |
| 有效唯一业务场景数（`business_unique`） | `9` | `9` | `{exact_P_M_P, exact_M_P_M, domain_diff_and_recovery} × {default, 3.0, 3.2}` |
| 本地通过唯一业务数（`local_passed_unique`） | `9` | `9` | 全部 9 项本地双入口断言通过 |
| 已重放双端参考唯一业务数（`reference_replayed_unique`） | `9` | `9` | PG 18.4 + MySQL 8.0.46 真实双端协议重放全部通过 |
| 非目标 PG 版本参考且清理通过数（`non_target_pg_diff_and_cleanup_unique`） | `9` | `9` | PG `180004` + MySQL `8.0.46` + 独立清理验证 |
| 完整精确参考（PG 18.6 + MySQL 8）且清理通过数（`full_diff_and_cleanup_unique`） | `0` | `0` | 本机缺失 PG `180006` 精确参考实例，绝不降级伪报 |
| 阶段事件数（`stage_event_count`） | `12` | `12` | `events.jsonl` 共 26 行（12 stage + 14 case），脱敏检查通过 |
| 实测断言数（`assertion_count`） | `7359` | `7359` | 由 `CoexistHarness.check` 与 ABS 共用比较函数真实累计 |
| 失败 / 超时 / 跳过 / 清理错误 | `0` / `0` / `0` / `0` | `0` / `0` / `0` / `0` | `failed = false`，`cleanup_errors = []` |
| 停服前资源基线期限与实测 | `5000ms` / `0ms` | `5000ms` / `0ms` | `resource_counts=[0, 0, 0]`，`running_workers=0`, `open_contexts=0`, `active_executing_queries=0`, `copy_out_*=0` |
| 停服后资源与双监听释放 | `[0, 0, 0]` / 双监听已关闭 | `[0, 0, 0]` / 双监听已关闭 | `pg_listener_closed = true`, `mysql_listener_closed = true`，`D`/`E` 删除并查 `information_schema.schemata` 确认消失 |

### 缺口

1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：本机 Homebrew PostgreSQL 18 为 `18.4`（`180004`），已在 PG 18.4 与 MySQL 8.0.46 完成全部四端差分重放、分阶段溢出与二进制线级载荷校验；待提供 PostgreSQL `18.6`（`180006`）参考实例时用同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 9`。
2. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不替代 RealTiKV 持久化验证（范围外）。

### 脱敏原始证据索引

- 改动前基线观测（无参考）：`target/pg20-coexist-pg20_15_abs_bounds-98159_61554_1-1798649393395/`
- 首次完整双端参考运行：`target/pg20-coexist-pg20_15_abs_bounds-1668_61991_1-1798649713125/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 同输入重复复验运行：`target/pg20-coexist-pg20_15_abs_bounds-2737_62274_1-1798649806637/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，验证新证据目录、新库对象、0 清理错误与脱敏合规）
