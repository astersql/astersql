# 任务 7：数据库切换与对象身份隔离（`pg20_coexist_database`）

验证状态：已完成本地与 PG 18.4 / MySQL 8.0.46 参考差分及清理验收（保留 PG 18.6 精确版本缺口，绝不降级伪报）

## 基本信息与测试入口

- **任务编号**：任务 7（批次 2）
- **来源任务**：`.plans/2026-12-30-postgresql18-双方言验收补证/plan.md` 与原大计划 20（`.plans/2026-10-24-postgresql18-后续整体实施/20-双方言共存与共享行为验收.md` 路线图第 8 章“同进程交替连接”）
- **基线源码 SHA**：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`；首批历史基线 `c84583fd558f6232fb400e19cfeb18aa0fe99a5c` 仅作回溯）
- **目标存储模式**：默认 `CreateAnalyzeSession` 测试存储（RealTiKV 实存储不在本轮范围）
- **Rust 集成测试入口**：`pkg/server/pg_client_integration_test.rs::pg20_coexist_database`（Rust `task_id = "pg20_07_database"`）
- **公共 Rust 探针**：`pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe`
- **共享双入口夹具**：`pkg/server/testdata/pg20_coexist_common.py`
- **Python 双入口验收脚本**：`pkg/server/testdata/pg20_coexist_07_database.py`
- **聚焦验证命令（领取 Cargo 共享槽位后执行）**：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_database -- --exact --nocapture --test-threads=1
  ```

## 冻结输入

- **同进程双 listener**：同一 AsterSQL `Server` 同时暴露 PostgreSQL 与 MySQL 临时 TCP listener，共享 `Domain`；运行期记录 `server_pid`、`pg_port`、`mysql_port`、`pg_backend_pid`、`mysql_connection_id`、`git_sha`、`git_dirty`、角色、编码、时区、`search_path`、`sql_mode`、协议与实际隔离级别。
- **唯一业务对象与哨兵**：
  - 唯一库 `D`：`D.t (id INT PRIMARY KEY, v INT)` 初态 `[(1, 10)]`。
  - 哨兵库 `E`：`E.t (id INT PRIMARY KEY, v INT)` 初态 `[(1, 90)]`。
  - 映射与双向读写核验：PG `A` 以 `dbname=D` 启动且全程**绝不发送 `USE`**；核对 `current_catalog`、`current_database()`、`current_schema()`（`public`）、`information_schema.tables`、`RowDescription` 的 `table` OID/`attribute` 与 `ColumnDefinition41` 的 `schema`/`table`/`org_table`；通过 PG `UPDATE public.t SET v = 12 WHERE id = 1` → MySQL 观察 `D.t = [(1, 12)]` 且 `E.t = [(1, 90)]`，再由 MySQL 在 `D` 上未限定 `UPDATE t SET v = 10 WHERE id = 1` → PG 观察 `public.t = [(1, 10)]` 且 `E.t = [(1, 90)]`，确证 `public.t` 与 `D.t` 为同一物理对象且与 `E.t` 严格隔离。
- **隔离级别与连接约束**：
  - PG `A`：`READ COMMITTED`（回读 `read committed`），初始及每步后事务状态均保持 `I`。
  - MySQL `M`：`READ COMMITTED`（回读 `READ-COMMITTED`）且 `autocommit = 1`；交替执行 `USE D`、`USE E`、`COM_INIT_DB D`、`COM_INIT_DB E` 与非法 `COM_INIT_DB`。
- **协议覆盖矩阵**：
  - PG `A`：系统 `libpq` 18.0（`libpq_version = 180000`）覆盖 `default`、`3.0`、`3.2`；每步同步覆盖 Simple（`SELECT current_catalog, current_database(), current_schema()`、`SELECT id, v FROM public.t ORDER BY id`、`SELECT v FROM public.t WHERE id = 1`、`SELECT v FROM t WHERE id = 1`）、`PQexecParams`（文本与二进制 `result_format = 0/1`，显式 `OID_INT4 = 23`）以及跨切换复用的命名 prepared statements（`PQprepare` / `PQdescribePrepared` / `PQexecPrepared` 文本与二进制）。
  - Raw PG Wire Describe 探测：`PROTOCOL_VERSION_30`（3.0）与 `PROTOCOL_VERSION_32`（3.2）核对 `Parse` + `Describe('S')` 的 `ParameterDescription` 与 `RowDescription`，记为 `category="probe"`，不计入有效业务数。
  - MySQL `M`：每步同步覆盖 `SELECT DATABASE()`、未限定 `SELECT v FROM t WHERE id = 1`（`COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE`，参数 `MYSQL_TYPE_LONG = 0x03`）以及显式限定 `SELECT id, v FROM D.t ORDER BY id`、`SELECT id, v FROM E.t ORDER BY id`。

## 逐方言预期值、元数据与阶段断言

1. **PG Wire Describe 探测（`t7_wire_describe_{3.0,3.2}`，`category="probe"`）**
   - `SELECT current_catalog, current_database(), current_schema()` 返回 `ParameterDescription = []` 与 3 列 `RowDescription`（`oid = 19`, `size = 64`, `mod = -1`）。
   - `SELECT v FROM public.t WHERE id = $1::int4` 返回 `ParameterDescription = [23]` 与 `RowDescription(name="v", oid=23, size=4, mod=-1, table>0, attribute=2)`。
2. **正向 M→A→M 交替切换（`t7_forward_use_and_init_db_{default,3.0,3.2}`，`category="business"`）**
   - 阶段：`init_and_mapping` → `step1_m_use_d_then_a_then_m` → `step2_m_use_e_then_a_then_m` → `step3_m_init_db_d_then_a_then_m`。
   - `M` `USE D` 后：`M` 读 `DATABASE() == D`、未限定 `t`（`COM_QUERY` / `COM_STMT`）均为 `"10"` 且 `ColumnDefinition41.schema == D`、限定 `D.t = [(1, 10)]`、`E.t = [(1, 90)]`；`A` 读 `current_catalog/current_database() == D`、`current_schema() == "public"`、`public.t` 与未限定 `t` 及文本/二进制参数化/预处理均为 `"10"` 且 `table` OID 与 `PQdescribePrepared` 完全一致、`attribute == 2`；`M` 复核仍为 `D / 10`。
   - `M` `USE E` 后：`M` 读 `DATABASE() == E`、未限定 `t` 均为 `"90"` 且 `ColumnDefinition41.schema == E`、限定 `D.t = [(1, 10)]`（`schema == D`）、`E.t = [(1, 90)]`（`schema == E`）；`A` 完全不受影响，全部路径保持 `D / "public" / "10"` 且 `table` OID 不漂移；`M` 复核仍为 `E / 90`。
   - `M` `COM_INIT_DB D` 后：`init_db(D)` 返回 OK，`M` 恢复 `DATABASE() == D` 与未限定 `t == "10"`（`schema == D`），`A` 保持 `D / "10"`，`M` 复核仍为 `D / 10`。
3. **反序 A→M→A 交替穿插（`t7_reverse_interleave_{default,3.0,3.2}`，`category="business"`）**
   - 阶段：`step1_a_before` → `step2_m_use_e_then_a` → `step3_m_init_db_d_then_a`。
   - `A` 先用复用 prepared statements 读取 `D / 10` → `M` `USE E`（读 `E / 90`）→ `A` 再次读取仍精确返回 `D / 10`（无目录或计划缓存串扰）→ `M` `COM_INIT_DB D`（读 `D / 10`）→ `A` 再次读取仍为 `D / 10`。
4. **非法 `COM_INIT_DB` 错误隔离与恢复（`t7_invalid_init_db_isolation_{default,3.0,3.2}`，`category="business"`）**
   - 阶段：`bad_init_db_from_d` → `legal_switch_to_e_after_error` → `bad_init_db_from_e` → `legal_restore_to_d`。
   - 当 `M` 处于 `D` 时，向不存在的 `{D}_nonexistent_coexist` 发 `COM_INIT_DB`：返回 MySQL 错误 `1049` / SQLSTATE `42000`；`M` 原库仍保持 `D` 且读 `t == "10"`，`A` 仍为 `D / "10"` 且 `tx_status == "I"`。
   - 紧接着合法 `COM_INIT_DB E` 成功，`M` 切换至 `E / "90"`，`A` 仍隔离于 `D / "10"`。
   - 当 `M` 处于 `E` 时，向不存在的 `{E}_nonexistent_coexist` 发 `COM_INIT_DB`：返回 `1049 / 42000`，`M` 保持 `E / "90"`（不回退到 `D`），`A` 仍隔离于 `D / "10"`。
   - 最后 `M` 合法执行 `USE D` 恢复初态 `D / "10"`，`A` 保持 `D / "10"`。
5. **参考端真实重放与差分**
   - **PostgreSQL 18.4（`server_version_num = 180004`，隔离临时实例）**：专用表重放 `SELECT current_catalog, current_database(), current_schema()`、限定/未限定读取、`PQprepare`/`PQdescribePrepared`/`PQexecPrepared`（含二进制 `10` = `0000000a`）。3 个身份字段的 `oid=19/size=64/mod=-1/format=0/table=0/attribute=0` 及 `v` 列的 `name="v"/oid=23/size=4/mod=-1/attribute=2` 与二进制载荷完全一致；记录两项已知非阻断元数据差异：
     1. 无别名 `SELECT current_database()` 输出列名：本地为 `"current_database()"`，PG 18.4 为 `"current_database"`（`current_catalog` 与 `current_schema` 列名完全一致）。
     2. 实例分配的表 OID：本地 `1073742146` vs PG 参考 `16384`（属正常实例对象 ID 差异）。
     因参考版本为 `180004` 而非目标 `180006`，记为 `non_target_version_replayed`，不计入 `full_diff_and_cleanup_unique`。
   - **MySQL 8.0.46（隔离临时实例）**：专用双库 `ref_d`/`ref_e` 完整重放 `USE ref_d` → `USE ref_e` → `COM_INIT_DB ref_d` → 非法 `COM_INIT_DB`（`1049/42000` + 原库保持）→ 合法 `COM_INIT_DB ref_e` → 非法 `COM_INIT_DB`（`1049/42000` + 保持 `ref_e`）→ `USE ref_d`；`COM_QUERY` 与 `COM_STMT` 的 11 项 `ColumnDefinition41` 元数据完全一致（`com_query_metadata_deltas = {}`，`com_stmt_metadata_deltas = {}`），错误码 `1049` 与 SQLSTATE `42000` 完全一致（消息文案格式轻微差异：`unknown database <db>` vs `Unknown database '<db>'`）。

## 运行期实测证据（2026-12-30）

### 首次现状基线观测（补断言前）

- 首次在沙盒内运行触发本地 `127.0.0.1` 连接权限拦截（`PermissionError: [Errno 1] Operation not permitted`），随后仅对集成测试命令使用沙盒外运行；原脚本首次观测通过 `1 passed`（证据目录 `target/pg20-coexist-pg20_07_database-71755_58172_1-1798646814233`），但暴露了以下缺口：`task_id` 漂移（`pg20_coexist_07_database` vs Rust `pg20_07_database`）、`assertion_count = 0`、`stage_event_count = 0`、无双向读写证明、无 `current_schema()` / 列来源 OID 断言、无每步限定 `D.t/E.t` 核验、无非法 `COM_INIT_DB` 后再合法切换与双库态错误保持校验、无真实双端参考重放与独立连接清理确认。

### 补齐断言后验证执行记录（首次完整双端参考 + 同输入重复复验）

- **代码基线**：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）
- **Cargo 共享槽位**：`slot-1`
- **绝对路径 `CARGO_TARGET_DIR`**：`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`
- **`PG_LIBPQ_LIBRARY`**：`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq_version = 180000`）
- **参考环境**：本机 `/tmp/pg20_ref_t07.XXXXXX` 隔离临时目录启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46，退出 `trap` 自动停服并删除临时目录，无 DSN 或口令打印/落盘
- **实际命令**：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_database -- --exact --nocapture --test-threads=1
  ```
- **退出码**：首次完整运行 `0`（耗时 `1.38s`）；同输入重复复验 `0`（耗时 `1.45s`）
- **Rust 测试数**：`1 passed; 0 failed; 0 ignored; 1366 filtered out`

### 有效计数、清理与缺口汇总（交大计划 21 消费）

| 指标 | 首次完整运行 | 同输入重复复验 | 说明 |
| --- | --- | --- | --- |
| `passed` / `unique` / `raw_case_records` | `12` / `12` / `12` | `12` / `12` / `12` | `duplicate_case_ids = []`（9 业务 + 2 wire describe 探测 + 1 清理状态） |
| 有效唯一业务场景数（`business_unique`） | `9` | `9` | `forward` / `reverse` / `invalid_init_db` × `default` / `3.0` / `3.2` |
| 本地通过唯一业务数（`local_passed_unique`） | `9` | `9` | 全部 9 项本地跨方言断言通过 |
| 已重放双端参考唯一业务数（`reference_replayed_unique`） | `9` | `9` | PG 18.4 + MySQL 8.0.46 真实同方言重放全部通过 |
| 非目标 PG 版本参考且清理通过数（`non_target_pg_diff_and_cleanup_unique`） | `9` | `9` | PG 18.4 + MySQL 8.0.46 差分与清理全部通过 |
| 完整精确参考（PG 18.6 + MySQL 8）且清理通过数（`full_diff_and_cleanup_unique`） | `0` | `0` | 本机仅有 PG `180004`，缺失精确 PG `180006` |
| 阶段事件数（`stage_event_count`） | `35` | `35` | `events.jsonl` 共 47 行（35 stage + 12 case），脱敏核查通过 |
| 实测断言数（`assertion_count`） | `6732` | `6732` | 由 `CoexistHarness.check` 真实累计 |
| 失败 / 超时 / 跳过 / 清理错误 | `0` / `0` / `0` / `0` | `0` / `0` / `0` / `0` | `failed = false`，`cleanup_errors = []` |
| 停服前资源归零期限与实测 | 期限 `5000ms` / 实测 `0ms` | 期限 `5000ms` / 实测 `0ms` | `resource_counts = [0, 0, 1]`，`copy_out_active_sessions = 0`，`table/query_guards = 0/0` |
| 停服后资源与双监听释放 | `[0, 0, 0]` / 双监听已关闭 | `[0, 0, 0]` / 双监听已关闭 | `pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 删除并查 `information_schema.schemata` 确认消失 |

### 缺口与说明

1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：本机 Homebrew PostgreSQL 18 为 `18.4`（`180004`），已在 PG 18.4 与 MySQL 8.0.46 完成真实双端重放；提供 PostgreSQL `18.6`（`180006`）参考实例后以同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 9`。
2. 观察到非阻断元数据差异：无别名 `SELECT current_database()` 输出列名本地为 `current_database()`，PG 18.4 为 `current_database`（已记录于 `events.jsonl` 的 `ident_name_deltas`；类型 OID 19 / 长度 64 / 值均一致，本次不改动共享 Rust 生产代码）。
3. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不替代 RealTiKV 持久化验证（范围外）。

### 脱敏原始证据索引

- 补断言前现状基线观测：`target/pg20-coexist-pg20_07_database-71755_58172_1-1798646814233/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 首次完整双端参考运行：`target/pg20-coexist-pg20_07_database-73701_58463_1-1798647006409/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 同输入重复复验运行：`target/pg20-coexist-pg20_07_database-74014_58534_1-1798647043020/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，验证每次重跑自动分配新目录与独立库且清理错误为 `0`）
