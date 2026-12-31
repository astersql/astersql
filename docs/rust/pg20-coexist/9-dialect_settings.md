# 任务 9：搜索路径与 SQL 模式隔离（`pg20_coexist_dialect_settings`）

验证状态：已完成本地与 PG 18.4 / MySQL 8.0.46 参考差分及清理验收（保留 PG 18.6 精确版本缺口，绝不降级伪报）

## 测试入口与产物

- Rust 集成测试入口：`pkg/server/pg_client_integration_test.rs::pg20_coexist_dialect_settings`（Rust `task_id = "pg20_09_dialect_settings"`）
- 公共 Rust 探针：`pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe`
- 共享双入口夹具：`pkg/server/testdata/pg20_coexist_common.py`
- Python 协议采集脚本：`pkg/server/testdata/pg20_coexist_09_dialect_settings.py`
- 计划来源：`.plans/2026-12-30-postgresql18-双方言验收补证/plan.md` 与 `9-搜索路径与SQL模式隔离.md`
- 聚焦验证命令（领取 Cargo 共享槽位后执行）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_dialect_settings -- --exact --nocapture --test-threads=1
  ```

## 冻结输入

- 同 Server 双入口实例：同一 `Server` 同时暴露 PostgreSQL 与 MySQL 临时 TCP listener，共享 `Domain`（存储模式：`CreateAnalyzeSession` 测试存储，不冒充 RealTiKV）；运行期采集并记录 `server_pid`、`pg_port`、`mysql_port`、`pg_backend_pid`、`mysql_connection_id`、`git_sha`、`git_dirty`、编码、时区、`search_path`、`sql_mode`、协议版本与实际隔离级别。
- 唯一业务夹具与哨兵：
  - 业务库 `D`（`D.t = [(1, 10)]`）与哨兵库 `E`（`E.t = [(1, 90)]`），表结构 `t (id INT PRIMARY KEY, v INT)`；清理守卫在首个 `CREATE DATABASE` 前登记，停服后于事务外 `DROP DATABASE IF EXISTS` 并查 `information_schema.schemata` 确认消失。
  - 对象映射核验：PG 连接 A 指定 `dbname=D`，`SELECT current_database(), current_schema(), current_user` 返回 `(D, public, root)`，`information_schema.tables` 验证 `D.t` 与 `E.t`，`public.t` 与 `D.t` 双向对应且哨兵 `E.t` 始终为 `[(1, 90)]`。
  - 隔离级别：PG `READ COMMITTED`（回读 `read committed`，事务态 `I`）；MySQL `READ COMMITTED` + `autocommit = 1`（回读 `('READ-COMMITTED', '1')`）。
- 各方言冻结设置与有辨识度的真实解析探针：
  - **PostgreSQL (`A`)**：在 `SET search_path TO public` 与 `SET search_path TO pg_catalog, public` 间切换。
    - 设置回读：`SHOW search_path`（`command = "SHOW"`，列名 `"search_path"`，`oid = 25`）与 `SELECT current_setting('search_path')`（列名 `"current_setting"`，`oid = 25`）精确匹配 `"public"` / `"pg_catalog, public"`。
    - 可区分名称解析探针：`SELECT current_schema()`（Simple & `PQexecParams`）在 `public` 下返回 `"public"`、在 `pg_catalog, public` 下返回 `"pg_catalog"`；`SELECT current_schemas(false), current_schemas(true) FROM pg_namespace WHERE nspname = 'public'`（Simple & `PQexecParams`，`oid = 1003`）在 `public` 下解析为 `["public"]` / `["pg_catalog", "public"]`，在 `pg_catalog, public` 下解析为 `["pg_catalog", "public"]` / `["pg_catalog", "public"]`。
    - 未限定业务表探针：`SELECT v FROM t WHERE id = 1`（Simple）及 `SELECT v FROM t WHERE id = $1::int4`（`PQexecParams` 文本/二进制、`PQprepare` + `PQdescribePrepared` + `PQexecPrepared` 文本/二进制，`OID_INT4 = 23`，二进制载荷 `0000000a`）均解析至 `D.t` 返回 `10`，并校验 7 字段 `RowDescription` 元数据与 `PQdescribePrepared` 一致。
    - 未限定目录表探针：`SELECT oid FROM pg_namespace WHERE nspname = 'public'`（Simple & `PQexecParams`，`oid = 26`、`size = 4`）返回一致的正整数 OID。
  - **MySQL (`M`)**：在 `SET SESSION sql_mode = ''` 与 `SET SESSION sql_mode = 'ANSI_QUOTES'` 间切换。
    - 设置回读：`SELECT @@sql_mode` 与 `SHOW SESSION VARIABLES LIKE 'sql_mode'` 精确匹配 `""` / `"ANSI_QUOTES"`（`warnings = 0`）。
    - 双引号解析探针：
      - `sql_mode = ''`：`SELECT "abc"` 经 `COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE/CLOSE` 均按字符串字面量返回 `"abc"`。
      - `sql_mode = 'ANSI_QUOTES'`：`SELECT "v" FROM D.t WHERE id = 1`（`COM_QUERY`）与 `SELECT "v" FROM D.t WHERE id = ?`（`COM_STMT_PREPARE/EXECUTE/CLOSE`，`MYSQL_TYPE_LONG`）将 `"v"` 解析为列标识符返回 `10`（`type_code = 0x03`、`charset = 63`、`decimals = 0`）；同时 `SELECT "abc"` 返回 MySQL 未知列错误 `1054` / `42S22`（`rows = []`、`affected_rows = 0`、无伪成功帧），后续 `SELECT 1` 正常返回。
- 各方言冻结非法值（不以对方方言语法报错替代）：
  - PG：`SET search_path TO` → `PGRES_FATAL_ERROR`，`SQLSTATE == "42601"`，`tx_status == "I"`，原值 `pg_catalog, public` 保留，含准备语句 `t9_val_*`（文本/二进制）在内的全部探针正常执行；显式 `RESET search_path`（`command = "RESET"`）恢复 `"public"`。
  - MySQL：`SET SESSION sql_mode = 'INVALID_COEXIST_MODE'` → `ok = False`，`error_code == 1231`，`sqlstate == "42000"`，原值 `ANSI_QUOTES` 保留，含 `COM_STMT` 在内的 `SELECT "v"` 探针正常执行；显式 `SET SESSION sql_mode = ''` 恢复空模式与双引号字面量语义。
- 协议与顺序矩阵：
  - PG libpq 模式：`default`、`3.0`、`3.2`（libpq 18.0，`libpq_version = 180000`）× 3 业务场景（`t9_order_a_m_a_*`、`t9_order_m_a_m_*`、`t9_invalid_settings_recovery_*`）= 9 项唯一业务场景。
  - PG Raw Wire `Parse` + `Describe('S')`：`PROTOCOL_VERSION_30`（3.0）与 `PROTOCOL_VERSION_32`（3.2），归类 `category="probe"`，不计入有效业务数。
  - 末尾独立连接终检：`t9_final_cleanup_check`，归类 `category="cleanup"`，不计入有效业务数。

## 逐方言预期断言与参考差分

1. **PG Wire Describe 探测（`t9_pg_wire_describe_{3.0,3.2}`，`category="probe"`）**
   - `Parse` + `Describe('S')`：`SELECT v FROM t WHERE id = $1::int4` 返回 `ParameterDescription = [23]` 与 `RowDescription(name="v", oid=23, size=4)`，`Close` + `Sync` 返回 `ReadyForQuery('I')`。
2. **`A -> M -> A` 交替隔离（`t9_order_a_m_a_{default,3.0,3.2}`，`category="business"`）**
   - 基线 (`public`, `''`) → A 切 `pg_catalog, public`（M 保持 `''` 且 `"abc"` 为字面量） → M 切 `ANSI_QUOTES`（A 保持 `pg_catalog, public`、`current_schema() = "pg_catalog"`、`t` 与 `pg_namespace` 正常） → A 切回 `public`（M 保持 `ANSI_QUOTES`、`"v"` 得 `10`、`"abc"` 报 `1054`/`42S22`），哨兵 `E.t = [(1, 90)]`。
3. **`M -> A -> M` 交替隔离（`t9_order_m_a_m_{default,3.0,3.2}`，`category="business"`）**
   - 基线 (`public`, `''`) → M 切 `ANSI_QUOTES`（A 保持 `public`、`current_schema() = "public"`） → A 切 `pg_catalog, public`（M 保持 `ANSI_QUOTES`） → M 切回 `''`（A 保持 `pg_catalog, public`），哨兵 `E.t = [(1, 90)]`。
4. **非法值与恢复（`t9_invalid_settings_recovery_{default,3.0,3.2}`，`category="business"`）**
   - 双端先置于 `pg_catalog, public` / `ANSI_QUOTES` → PG 执行 `SET search_path TO`（`42601`、`I`），验证 A 原值与准备语句、M `ANSI_QUOTES` 均无污染 → MySQL 执行 `SET SESSION sql_mode = 'INVALID_COEXIST_MODE'`（`1231`/`42000`），验证 M 原值与准备语句、A `pg_catalog, public` 均无污染 → 双端恢复初值（`RESET search_path` / `SET SESSION sql_mode = ''`）并全探针复核。
5. **参考端真实重放与差分**
   - **PostgreSQL 18.4（`server_version_num = 180004`，隔离临时实例）**：在专用表 `public.pg20_ref_t9_*` 上完整重放 `SET search_path TO public`、`SET search_path TO pg_catalog, public`、`SHOW search_path`、`current_setting('search_path')`、`current_schema()`、`current_schemas(false/true)`、未限定表查询（Simple / `PQexecParams` 文本与二进制 / `PQprepare`+`PQdescribePrepared`+`PQexecPrepared` 文本与二进制）、`pg_namespace` OID、`SET search_path TO`（`42601`）与 `RESET search_path`，并在 `finally` 删表且查 `pg_tables` 确认消失。核心语义、命令标签、`42601` 错误码、字段 `name/oid/size/format` 完全一致；如实记录两项非阻断格式/实例差异：
     - 实例分配的表 OID：`table_simple.table`（local `1073742146` vs ref `16384`）。
     - `current_schemas` 文本数组引号风格：local 输出带双引号元素 `{"public"}` / `{"pg_catalog","public"}`，PG 18.4 输出 `{public}` / `{pg_catalog,public}`（两者 `oid = 1003` 与解析后名称列表 `["public"]` / `["pg_catalog", "public"]` 完全一致）。
     - 因参考版本为 `180004` 而非目标 `180006`，记为 `non_target_version_replayed`，不计入 `full_diff_and_cleanup_unique`。
   - **MySQL 8.0.46（隔离临时实例）**：在专用库 `pg20_ref_t9_*` 上完整重放 `''` 与 `ANSI_QUOTES` 切换、`SELECT @@sql_mode`、`SHOW SESSION VARIABLES LIKE 'sql_mode'`、`SELECT "abc"`（`COM_QUERY` + `COM_STMT`）、`SELECT "v"`（`COM_QUERY` + `COM_STMT`）、`1054`/`42S22` 与 `1231`/`42000` 及恢复，并在 `finally` 删库且查 `information_schema.schemata` 确认消失。`ANSI_QUOTES` 路径列定义元数据完全一致（`metadata_deltas = {}`）；`''` 模式下字符串字面量 `"abc"` 的默认排序规则 `charset` 存在已知方言默认差异（local `46` `utf8mb4_bin` vs MySQL 8.0.46 `45` `utf8mb4_general_ci`），已如实记录。

## 运行期实测证据（2026-12-30）

### 首次基线与补断言记录

- **首次基线观测（补断言前）**：槽位 `slot-1`（`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`），退出码 `0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（`1.10s`），证据目录 `target/pg20-coexist-pg20_09_dialect_settings-74894_58679_1-1798647204286`。检出原脚本缺陷：`task_id` 未与 Rust 对齐、`assertion_count = 0`、`stage_event_count = 0`、无 `current_schema()` / `current_schemas(...)` 等可区分名称解析探针、单端参考探测误记入 `business` 类别且未做双端差分与清理核验。
- **生产代码核查**：实测 AsterSQL 在 PG `search_path`（`pkg/server/pg_session.rs`、`pkg/server/pg_name.rs`、`pkg/server/pg_catalog.rs`）与 MySQL `sql_mode`（`pkg/server/conn.rs`）间完全隔离，无生产缺陷，未修改任何共享 Rust 或共用 Python 文件。附注：独立 `SELECT current_schemas(false)` 不命中 `pg_catalog_query.rs` 路由，改由同语句查询 `SELECT current_schemas(false), current_schemas(true) FROM pg_namespace WHERE nspname = 'public'` 后在本地与 PG 18.4 均正常执行。

### 验证执行记录（Run 1 与同输入重复复验 Run 2）

- 代码基线：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）
- 语法检查（沙盒内）：`python3 -B -c "import ast; ast.parse(open('pkg/server/testdata/pg20_coexist_09_dialect_settings.py').read()); print('syntax ok')"` 退出码 `0`
- Cargo 共享槽位：Run 1 与 Run 2 均为 `slot-1`（绝对路径 `CARGO_TARGET_DIR = /Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`，退出已释放锁）
- `PG_LIBPQ_LIBRARY`：`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq_version = 180000`）
- 参考环境：本机隔离临时目录 `/tmp/pg20_ref_t09.XXXXXX` 启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46（测试后 `trap` 已停服并清除临时目录，已核查证据文件无 DSN/口令落盘）
- 实际命令：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_dialect_settings -- --exact --nocapture --test-threads=1
  ```
- 退出码：Run 1 `0`（`1.32s`），Run 2 `0`（`1.33s`）
- Rust 测试数：两次均为 `1 passed; 0 failed; 0 ignored; 1366 filtered out`

### 有效计数、清理与缺口汇总（交大计划 21 消费）

| 指标 | Run 1 实测 | Run 2 复验 | 说明 |
| --- | --- | --- | --- |
| `passed` / `unique` / `raw_case_records` | `12` / `12` / `12` | `12` / `12` / `12` | `duplicate_case_ids = []`（9 业务 + 2 wire describe 探测 + 1 清理终检） |
| 有效唯一业务场景数（`business_unique`） | `9` | `9` | `a_m_a` / `m_a_m` / `invalid_settings_recovery` × `default` / `3.0` / `3.2` |
| 本地通过唯一业务数（`local_passed_unique`） | `9` | `9` | 全部 9 项本地跨方言断言通过 |
| 已重放双端参考唯一业务数（`reference_replayed_unique`） | `9` | `9` | PG 18.4 + MySQL 8.0.46 协议重放与差分全部通过 |
| 非目标 PG 参考差分且清理通过数（`non_target_pg_diff_and_cleanup_unique`） | `9` | `9` | PG `180004` + MySQL `8.0.46` + 独立清理验证 |
| 完整精确参考（PG 18.6 + MySQL 8）且清理通过数（`full_diff_and_cleanup_unique`） | `0` | `0` | 本机仅有 PG `180004`，缺失精确 PG `180006` |
| 阶段事件数（`stage_event_count`） | `41` | `41` | `events.jsonl` 共 53 行（41 stage + 12 case） |
| 实测断言数（`assertion_count`） | `5108` | `5108` | 由 `CoexistHarness.check` 真实累计 |
| 失败 / 超时 / 跳过 / 清理错误 | `0` / `0` / `0` / `0` | `0` / `0` / `0` / `0` | `failed = false`，`cleanup_errors = []` |
| 停服前资源归零期限与实测 | `5000ms` / `0ms`（`[0, 0, 1]`） | `5000ms` / `0ms`（`[0, 0, 0]`） | `running_workers = 0`，`open_contexts = 0`，`copy_out_active_sessions = 0`，`table/query_guards = 0/0` |
| 停服后资源与双监听释放 | `[0, 0, 0]` / 双监听已关闭 | `[0, 0, 0]` / 双监听已关闭 | `pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 删除并查 `information_schema.schemata` 确认消失 |

### 缺口

1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：本机 Homebrew PostgreSQL 18 为 `18.4`（`180004`），已在 PG 18.4 与 MySQL 8.0.46 完成真实双端重放，待提供 PostgreSQL `18.6`（`180006`）参考实例时用同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 9`。
2. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不替代 RealTiKV 持久化验证（范围外）。

### 脱敏原始证据索引

- 首次基线观测（补断言前，无参考实例）：`target/pg20-coexist-pg20_09_dialect_settings-74894_58679_1-1798647204286/`
- Run 1（补断言后首次完整 PG 18.4 + MySQL 8.0.46 双端参考验证）：`target/pg20-coexist-pg20_09_dialect_settings-78802_59169_1-1798647583867/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- Run 2（同输入重复复验）：`target/pg20-coexist-pg20_09_dialect_settings-79212_59231_1-1798647617399/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，验证重复执行自动分配新目录与独立库且清理错误为 `0`）
