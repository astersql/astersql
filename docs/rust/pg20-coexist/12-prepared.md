# 任务 12 验收文档：预处理对象与参数私有性（`pg20_coexist_prepared`）

验证状态：已完成最小生产修复、本地全路径验收与 PG 18.4 / MySQL 8.0.46 双端参考差分及清理验收（保留精确 PG 18.6 `180006` 参考缺口与未跟踪/混脏文件提交说明，绝不降级伪报）

## 测试入口与产物

- Rust 集成测试入口：`pkg/server/pg_client_integration_test.rs::pg20_coexist_prepared`（Rust `task_id = "pg20_12_prepared"`）
- 公共 Rust 探针：`pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe`
- 共享双入口夹具：`pkg/server/testdata/pg20_coexist_common.py`
- Python 双入口验收脚本：`pkg/server/testdata/pg20_coexist_12_prepared.py`
- 最小生产修复与独立回归单测：
  - `pkg/session/runtime/control.rs`：新增 `mysql_cast_int_field_type` 并在 `prepare_protocol_bytes_with_types` 中对 MySQL `ast::ExprKind::Cast { Tp, .. }`（`TypeLonglong`）保留 `TypeLonglong`、`charset="binary"`（`63`）、`BinaryFlag`（`0x80`）、`decimal=0` 及默认显示宽度。
  - `pkg/session/runtime/system_query.rs`：在 `execute_constant_select` 中对 MySQL `ast::ExprKind::Cast { Tp, .. }`（`TypeLonglong`）返回对应 `ConcreteResultField`，使 `COM_STMT_EXECUTE`（整数与 `NULL`）及 `COM_QUERY` 输出 `MYSQL_TYPE_LONGLONG (8)` 元数据与 8 字节小端二进制整数编码。
  - `pkg/server/conn_test.rs::mysql_prepared_cast_signed_returns_longlong_metadata_and_binary_row`：验证 `COM_STMT_PREPARE` + `COM_STMT_EXECUTE(33)` + `COM_STMT_EXECUTE(NULL)` 返回 `charset=63, length=22, type_code=8, flags=0x80(signed), decimals=0` 及精确二进制行载荷。
- 计划来源：`.plans/2026-12-30-postgresql18-双方言验收补证/plan.md` 与 `12-预处理对象与参数私有性.md`
- 聚焦验证命令（领取 Cargo 共享槽位后执行）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_prepared -- --exact --nocapture --test-threads=1
  ```

## 冻结输入

- 同进程双 listener 与唯一夹具初态：
  - 同一 `Server` 暴露 PostgreSQL 与 MySQL 临时 TCP listener，共享 `Domain`（存储模式：`CreateAnalyzeSession` 测试存储，不冒充 RealTiKV）。
  - 唯一业务库 `D`（`public.t` ↔ `{db_d}.t = [(1, 10)]`）与哨兵库 `E`（`{db_e}.t = [(1, 90)]`），READ COMMITTED + MySQL `autocommit = 1`，PG 初始事务态 `I`。
- 同名预处理对象与参数：
  - PG 连接 A 与 PG 连接 B 使用完全相同的命名 statement `"coexist_stmt"`（`SELECT $1::int4 AS v`，参数 OID `[23]`）与命名 portal `"coexist_portal"`；另在 A 上验证双参数 `"coexist_multi"`（`SELECT $1::int4 AS a, $2::int8 AS b`，参数 OID `[23, 20]`，覆盖文本 `(12, 90000000002)`、混合 NULL `(NULL, -90000000002)` 与二进制 `(-23, 90000000003)`）。
  - 交错执行顺序固定为 `M(33) -> A(11) -> B(22) -> M(44)`；随后在 A 与 M 上重绑 SQL `NULL`，在 B 上重绑二进制 `int4(55)`（大端 `00000037`，`param_formats=[1], result_formats=[1]`）。
  - MySQL 连接 M 使用 `COM_STMT_PREPARE` / `COM_STMT_EXECUTE` / `COM_STMT_CLOSE` 执行 `SELECT CAST(? AS SIGNED) AS v`，绑定 `33` / `44` / `NULL` / `99` / `36` / `102`。
- PG portal 跨 `Sync` 生命周期对照（已由 PG 18.4 实测校准）：
  - **隐式事务负例（无 `BEGIN`）**：`Bind("coexist_portal") + Describe('P') + Sync` 结束隐式事务并返回 `ReadyForQuery('I')`，命名 portal 被销毁；随后 `Execute("coexist_portal")` 返回 SQLSTATE `34000`（无 `DataRow`、无 `CommandComplete`、`ReadyForQuery('I')`），statement 仍存活且连接立即可执行合法查询恢复。
  - **显式事务正例（A 与 B 各自 `BEGIN`）**：`Bind + Describe('P') + Sync` 保持 `ReadyForQuery('T')`，同名 portal `"coexist_portal"` 在 A/B 上跨 `Sync` 各自存活且参数私有，交错 `Execute` 返回 `11` / `22`。
- 协议矩阵（5 个唯一业务场景 + 1 夹具探测 + 1 独立清理终检）：
  - RawPgWire：`PROTOCOL_VERSION_30`（`wire_3.0`）与 `PROTOCOL_VERSION_32`（`wire_3.2`）完整 `Parse / Bind / Describe(S/P) / Execute / Close(P/S) / Sync`；
  - libpq：`default`、`3.0`、`3.2`（libpq 18.0，`libpq_version = 180000`）下 `PQprepare / PQdescribePrepared / PQexecPrepared / DEALLOCATE`；
  - MySQL Wire：`COM_STMT_PREPARE / COM_STMT_EXECUTE / COM_STMT_CLOSE`。

## 逐方言实测结果与参考差分（2026-12-30）

### 1. PostgreSQL 侧（本地 AsterSQL vs PG 18.4 参考，100% 一致）

- **描述与参数数量**：`Describe('S', "coexist_stmt")` 返回 `ParameterDescription = [23]`、`RowDescription = [{name: "v", oid: 23, size: 4, mod: -1, format: 0, table: 0, attribute: 0}]`；`coexist_multi` 返回 `ParameterDescription = [23, 20]` 与 2 列 7 字段 `RowDescription`（`a: 23/4/-1`, `b: 20/8/-1`），与 PG 18.4 逐字段完全一致。
- **隐式事务销毁与显式事务存活**：无 `BEGIN` 时 `Sync` 后 `Execute` 报 `34000`（`I`）；`BEGIN` 内跨 `Sync` 存活（`T`），A=`11`、B=`22` 与 PG 18.4 完全一致。
- **双参、NULL 与二进制重绑**：`[23, 20]` 文本/混合 NULL/二进制、A 重绑 `NULL`（保持 `oid=23, size=4, mod=-1, format=0`）、B 重绑二进制 `55`（`00000037`，`format=1`）全部通过且与 PG 18.4 完全一致。
- **定向关闭与缺失对象错误契约及恢复**：
  - `Close('P', "coexist_portal")` 仅关闭 A 的 portal：A 在事务内 `Describe('P')` 报 `34000`（`tx_status='E'`，`ROLLBACK` 恢复为 `'I'`），空闲态 `Execute` 报 `34000`（`'I'`），无 `DataRow`/`CommandComplete`；A 的 `"coexist_stmt"` 仍可重新绑定执行 `66`，B 的同名 `"coexist_portal"` 仍存活（`format=1`）且 M 不受影响。
  - `Close('S', "coexist_stmt")` / `DEALLOCATE coexist_stmt` 仅关闭 A 的 statement：A 上 `Describe('S')` / `Bind` / `PQexecPrepared` 报 `26000`（`'I'`），缺失 statement 报 `26000`、缺失 portal 报 `34000`；A 立即恢复并重建 `"coexist_stmt"` 执行 `70`；B 的同名对象（`88` / `26` / `101`）与 M 的 `stmt_id`（`99` / `36`）全部不受影响。
  - 与 PG 18.4 双连接 RawPgWire (`3.0`/`3.2`) 和 libpq 轨迹 1-to-1 差分全部一致（`wire_match = true`, `libpq_match = true`）。因 PG 参考为 `180004` 而非目标 `180006`，记为 `non_target_version_replayed`，不计入 `full_diff_and_cleanup_unique`。

### 2. MySQL 侧（本地 AsterSQL vs MySQL 8.0.46 参考，修复后全部通过）

- **准备与执行列元数据**：
  - 修复前：`COM_STMT_PREPARE` 返回 `type_code=253, charset=46, length=5, flags=0, decimals=31`，`COM_STMT_EXECUTE` 返回 `type_code=253, charset=45, length=1024, flags=0, decimals=0`（30 处失败）。
  - 修复后：`COM_STMT_PREPARE` 与 `COM_STMT_EXECUTE`（整数 `33`/`44`/`99`/`36`/`102` 与 `NULL`）均返回 `catalog="def", schema="", table="", org_table="", name="v", org_name="", type_code=8 (MYSQL_TYPE_LONGLONG), flags=128 (BINARY_FLAG, signed), charset=63 (binary), length=22, decimals=0` 及 8 字节小端二进制整数行编码。
  - 与 MySQL 8.0.46（`type_code=8, flags=128, charset=63, length=21, decimals=0`）对比，10/11 列定义字段完全一致，唯一非阻断差异为 Go TiDB 既有 `CAST(... AS SIGNED)` 显示宽度 `length`（local `22` vs MySQL 8.0.46 `21`，与 `pg_query_test::pg_function_01_mysql` 实测 `length=22` 及任务 13 既有说明一致），已如实记录于 `mysql_diff`。
- **关闭与缺失错误契约及恢复**：
  - `COM_STMT_CLOSE(stmt_id)` 后执行已关闭 `stmt_id` 与不存在 `999999` 均返回 `error_code = 1243`, `sqlstate = "HY000"`, `columns = []`, `rows = []`（与 MySQL 8.0.46 完全一致）；PG B 不受影响；MySQL M 重新 `COM_STMT_PREPARE` + `COM_STMT_EXECUTE(102)` 恢复成功。

## 运行期实测证据

### 修复前基线观测与缺陷复现

- 首次基线观测（补断言前，无参考实例）：槽位 `slot-1`，退出码 `101`（`0 passed; 1 failed`，`0.73s`），证据目录 `target/pg20-coexist-pg20_12_prepared-81710_59598_1-1798647853590`，在 `COM_STMT_EXECUTE` 处暴露 `type_code=253`。
- 补断言后、修复前全量 PG 18.4 + MySQL 8.0.46 观测：槽位 `slot-1`，退出码 `101`（`0 passed; 1 failed`，`1.19s`），证据目录 `target/pg20-coexist-pg20_12_prepared-91971_60689_1-1798648647791`，精确定位 30 处 `COM_STMT_PREPARE(5)` / `COM_STMT_EXECUTE(25)` `CAST(? AS SIGNED)` 列元数据退化，且全部 PG 与隔离/错误/清理断言通过。

### 修复后格式、回归单测与连续两次双端参考复验（Run 1 & Run 2）

- 代码基线：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）
- 格式化检查（沙盒内，仅修改的 Rust 文件）：
  ```bash
  DEVELOPER_DIR=/Library/Developer/CommandLineTools rustfmt --edition 2024 --config skip_children=true pkg/session/runtime/control.rs pkg/session/runtime/system_query.rs pkg/server/conn_test.rs
  ```
  退出码 `0`。
- 新增回归单测与相邻测试（槽位 `slot-1`，`CARGO_TARGET_DIR = /Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`）：
  - `env -u LDFLAGS cargo test --locked -p astersql-server --lib conn_test::mysql_prepared_cast_signed_returns_longlong_metadata_and_binary_row -- --exact --nocapture --test-threads=1` → 退出码 `0`，`1 passed; 0 failed; 0 ignored; 1369 filtered out`（`0.48s`）
  - `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg_function_01_mysql -- --nocapture --test-threads=1` → 退出码 `0`，`1 passed; 0 failed; 0 ignored; 1369 filtered out`（`0.54s`，输出 `charset=63 length=22 code=8 flags=129 decimals=0`）
  - `env -u LDFLAGS cargo test --locked -p astersql-server --lib conn_test::mysql_error_code_and_state_coexist_settings_and_stmt_mappings -- --exact --nocapture --test-threads=1` → 退出码 `0`，`1 passed; 0 failed; 0 ignored; 1369 filtered out`（`0.00s`）
- 连续两次双端参考复验（槽位 `slot-1`，`CARGO_TARGET_DIR = /Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`，`PG_LIBPQ_LIBRARY = /opt/homebrew/opt/libpq/lib/libpq.5.dylib`，本机临时 `/tmp/pg20_ref_t12.XXXXXX` 启停隔离 PG 18.4 `180004` + MySQL 8.0.46，退出 `trap` 停服并清除，已核查证据无 DSN/口令）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_prepared -- --exact --nocapture --test-threads=1
  ```
  - **Run 1**：退出码 `0`，`1 passed; 0 failed; 0 ignored; 1369 filtered out`（`1.18s`）
  - **Run 2**：退出码 `0`，`1 passed; 0 failed; 0 ignored; 1369 filtered out`（`0.85s`）

### 有效计数、清理与缺口汇总（交大计划 21 消费）

| 指标 | Run 1 实测 | Run 2 复验 | 说明 |
| --- | --- | --- | --- |
| `passed` / `unique` / `raw_case_records` | `7` / `7` / `7` | `7` / `7` / `7` | `duplicate_case_ids = []`（1 夹具探测 + 5 业务 + 1 清理终检） |
| 有效唯一业务场景数（`business_unique`） | `5` | `5` | RawPgWire `3.0`/`3.2` + libpq `default`/`3.0`/`3.2` |
| 本地通过唯一业务数（`local_passed_unique`） | `5` | `5` | 全部 5 项本地跨方言断言通过 |
| 已重放双端参考唯一业务数（`reference_replayed_unique`） | `5` | `5` | PG 18.4 + MySQL 8.0.46 协议重放与差分全部通过 |
| 非目标 PG 参考差分且清理通过数（`non_target_pg_diff_and_cleanup_unique`） | `5` | `5` | PG `180004` + MySQL `8.0.46` + 独立清理验证 |
| 完整精确参考（PG 18.6 + MySQL 8）且清理通过数（`full_diff_and_cleanup_unique`） | `0` | `0` | 本机仅有 PG `180004`，缺失精确 PG `180006` |
| 阶段事件数（`stage_event_count`） | `7` | `7` | `events.jsonl` 共 14 行（7 stage + 7 case） |
| 实测断言数（`assertion_count`） | `1587` | `1587` | 由 `CoexistHarness.check` 真实累计 |
| 失败 / 超时 / 跳过 / 清理错误 | `0` / `0` / `0` / `0` | `0` / `0` / `0` / `0` | `failed = false`，`cleanup_errors = []` |
| 停服前资源归零期限与实测 | `5000ms` / `0ms`（`[0, 0, 0]`） | `5000ms` / `0ms`（`[0, 0, 1]`） | `running_workers = 0`，`open_contexts = 0`，`active_executing_queries = 0`，`copy_out_active_sessions = 0`，`table/query_guards = 0/0` |
| 停服后资源与双监听释放 | `[0, 0, 0]` / 双监听已关闭 | `[0, 0, 0]` / 双监听已关闭 | `pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 删除并查 `information_schema.schemata` 确认消失 |

## 缺口

1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：本机 Homebrew PostgreSQL 18 为 `18.4`（`180004`），已在 PG 18.4 与 MySQL 8.0.46 完成真实双端重放，待提供 PostgreSQL `18.6`（`180006`）参考实例时用同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 5`。
2. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不替代 RealTiKV 持久化验证（范围外）。

## 脱敏原始证据索引

- 首次基线观测（补断言前，暴露 `COM_STMT_EXECUTE` `type_code=253`）：`target/pg20-coexist-pg20_12_prepared-81710_59598_1-1798647853590/`
- 补断言后、修复前全量 PG 18.4 + MySQL 8.0.46 复现观测：`target/pg20-coexist-pg20_12_prepared-91971_60689_1-1798648647791/`
- 修复后 Run 1（完整 PG 18.4 + MySQL 8.0.46 双端参考通过）：`target/pg20-coexist-pg20_12_prepared-6598_62921_1-1798650505813/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 修复后 Run 2（同输入连续复验通过）：`target/pg20-coexist-pg20_12_prepared-6683_62946_1-1798650507444/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，验证重复运行自动分配新证据目录与独立库且清理错误为 `0`）
