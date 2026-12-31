# 任务 8：时区设置跨入口隔离（`pg20_coexist_timezone`）

验证状态：已完成本地与 PG 18.4 / MySQL 8.0.46 参考差分及清理验收（保留 PG 18.6 精确版本缺口，绝不降级伪报）

## 测试入口与产物

- Rust 集成测试入口：`pkg/server/pg_client_integration_test.rs::pg20_coexist_timezone`（Rust `task_id = "pg20_08_timezone"`）
- 公共 Rust 探针：`pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe`
- 共享双入口夹具：`pkg/server/testdata/pg20_coexist_common.py`
- Python 协议采集脚本：`pkg/server/testdata/pg20_coexist_08_timezone.py`
- 计划来源：`.plans/2026-12-30-postgresql18-双方言验收补证/plan.md` 与 `8-时区设置跨入口隔离.md`
- 聚焦验证命令（领取 Cargo 共享槽位后执行）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_timezone -- --exact --nocapture --test-threads=1
  ```

## 冻结输入

- **同 Server 双入口实例**：同一 AsterSQL `Server` 同时暴露 PostgreSQL 与 MySQL 临时 TCP listener，共享 `Domain`（存储模式：`CreateAnalyzeSession` 测试存储，不冒充 RealTiKV）；运行期采集并记录 `server_pid`、`pg_port`、`mysql_port`、`pg_backend_pid`、`mysql_connection_id`、`git_sha`、`git_dirty`、角色、编码、时区、`search_path`、`sql_mode`、协议与实际隔离级别。
- **唯一对象夹具与映射验证**：
  - 业务库 `D`、哨兵库 `E`，均含表 `t (id INT PRIMARY KEY, v INT)`，初态 `D.t = [(1, 10)]`、`E.t = [(1, 90)]`；清理守卫在首个 `CREATE DATABASE` 之前登记。
  - 在 `D` 中经 MySQL 在 `SET time_zone = '+00:00'` 下创建并写入专用探针表 `D.tz_probe (id INT PRIMARY KEY, ts TIMESTAMP)`，插入唯一时刻 `(1, '2026-01-01 00:00:00')`（对应 Unix 秒 `1767225600`、PG Epoch 微秒 `820454400_000_000`）。
  - 对象映射核验：PG 连接 A 连接 `dbname=D`，核验 `SELECT current_database(), current_schema(), current_user` 为 `(D, public, root)`，`information_schema.tables` 包含 `(D, t)`、`(D, tz_probe)`、`(E, t)`，`public.t` 精确对应 `D.t` 且 `E.t` 保持哨兵值 `[(1, 90)]`。
  - 隔离级别配置与回读：PG 为 `read committed` 且初始 `tx_status = I`，MySQL 为 `READ-COMMITTED` 且 `autocommit = 1`。
- **各方言冻结的 UTC 与固定偏移设置（含地区名对照与符号方向校验）**：
  - **PostgreSQL (`A`)**（探针时刻 `'2026-01-01 00:00:00+00'`，PG 二进制 8 字节载荷恒为 `0002ea2f52ba0000`）：
    - `'UTC'`：`SHOW TimeZone == 'UTC'`、`PQparameterStatus("TimeZone") == 'UTC'`，Simple / Extended `PQexecParams`（text→text）/ `PQexecPrepared`（text→text、bin→text）均显示 `'2026-01-01 00:00:00+00'`，binary 输出（`result_format=1`）恒为 `0002ea2f52ba0000`。
    - `'Etc/GMT-8'`（IANA 固定偏移东八区，POSIX 符号约定 `-8` 表示东八区 `+08`，无 DST，在 PG 18.4 与 AsterSQL 双端严格一致）：`SHOW TimeZone == 'Etc/GMT-8'`、`PQparameterStatus("TimeZone") == 'Etc/GMT-8'`，显示 `'2026-01-01 08:00:00+08'`，binary 时刻载荷恒为 `0002ea2f52ba0000`。
    - `'Etc/GMT+8'`（IANA 固定偏移西八区，POSIX 符号约定 `+8` 表示西八区 `-08`，符号方向对照）：`SHOW TimeZone == 'Etc/GMT+8'`，显示 `'2025-12-31 16:00:00-08'`，binary 时刻载荷恒为 `0002ea2f52ba0000`。
    - `'Asia/Shanghai'`（保留原地区名对照）：`SHOW TimeZone == 'Asia/Shanghai'`、`PQparameterStatus("TimeZone") == 'Asia/Shanghai'`，显示 `'2026-01-01 08:00:00+08'`，binary 时刻载荷恒为 `0002ea2f52ba0000`。
  - **MySQL (`M`)**（ISO 8601 偏移表示，读取 `D.tz_probe`）：
    - `'+00:00'`：`SHOW VARIABLES LIKE 'time_zone'` == `[['time_zone', '+00:00']]`，`SELECT @@time_zone` == `[['+00:00']]`，`COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE` 读取 `SELECT ts FROM D.tz_probe WHERE id = 1` 均返回 `'2026-01-01 00:00:00'`。
    - `'+08:00'`：`SHOW VARIABLES LIKE 'time_zone'` == `[['time_zone', '+08:00']]`，`SELECT @@time_zone` == `[['+08:00']]`，`COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE` 均返回 `'2026-01-01 08:00:00'`。
- **冻结非法设置**：
  - PG：`SET TIME ZONE 'Mars/Phobos'`（预期 `SQLSTATE == "22023"`、`tx_status == "I"`、无伪成功帧）。
  - MySQL：`SET time_zone = 'Mars/Phobos'`（预期 `error_code == 1298`、`sqlstate == "HY000"`、无伪成功列/行）。
- **协议覆盖矩阵**：
  - `RawPgWire` v3.0 与 v3.2：`Parse("w_tz_param", "SELECT $1::timestamptz AS ts", [1184])` + `Describe('S')` + `Close('S')` + `Sync`（记为 `category="probe"`，不计入有效业务数）。
  - libpq `h.protocol_modes()`（`default`、`3.0`、`3.2`，libpq 18.0 `libpq_version = 180000`）：覆盖 Simple Q、`PQexecParams`（text→text 与 bin→bin）、`PQprepare` / `PQdescribePrepared` / `PQexecPrepared`（text→text、bin→text、text→bin）。
  - MySQL wire：`COM_QUERY` 与 `COM_STMT_PREPARE` / `COM_STMT_EXECUTE` / `COM_STMT_CLOSE`。

## 逐方言预期值、元数据、错误链与阶段断言

1. **PG Wire Describe 探测（`t8_wire_describe_{3.0,3.2}`，`category="probe"`）**
   - `ParameterDescription == [1184]`，`RowDescription == [name="ts", oid=1184, size=8, mod=-1, format=0, table=0, attribute=0]`，随后 `Close('S')` + `Sync` 回到 `Z('I')`。
2. **固定偏移 `A → M → A` 交替与 POSIX 符号方向校验（`t8_fixed_offset_a_m_a_{default,3.0,3.2}`，`category="business"`）**
   - 阶段：`init_and_mapping` → `baseline_utc` → `after_pg_fixed_east8` → `after_mysql_plus8` → `after_pg_utc` → `after_mysql_utc` → `after_pg_fixed_west8_sign_proof` → `restore_utc`。
   - 每次只改动一端：PG 切换至 `'Etc/GMT-8'` 时 PG 立即切换为 `08:00:00+08`（binary 时刻不变 `0002ea2f52ba0000`）而 MySQL 保持 `+00:00` / `00:00:00`；随后仅改 MySQL 至 `'+08:00'` 时 MySQL 切换为 `08:00:00` 而 PG 保持 `Etc/GMT-8` / `08:00:00+08`；再依次仅改 PG 回 `'UTC'`、仅改 MySQL 回 `'+00:00'`；最后仅改 PG 至 `'Etc/GMT+8'` 核 `2025-12-31 16:00:00-08` 与不变二进制时刻且 MySQL 保持 `+00:00`，再切回 `'UTC'`。
   - 每步校验 PG 7 项 `pg_field_meta`（`name="ts", oid=1184, size=8, mod=-1, format=0/1, table=0, attribute=0`）与 MySQL `ColumnDefinition41`（`catalog="def", schema=D, table="tz_probe", org_table="tz_probe", name="ts", org_name="ts", type_code=7, charset=63, length=19, decimals=0, warnings=0`）。
3. **固定偏移逆序 `M → A → M` 交替（`t8_fixed_offset_m_a_m_{default,3.0,3.2}`，`category="business"`）**
   - 阶段：`after_mysql_plus8` → `after_pg_fixed_east8` → `after_mysql_utc` → `after_pg_utc`。
   - 先仅改 MySQL 至 `'+08:00'`（PG 保持 `UTC` / `00:00:00+00`）→ 再仅改 PG 至 `'Etc/GMT-8'`（MySQL 保持 `+08:00` / `08:00:00`）→ 再仅改 MySQL 回 `'+00:00'`（PG 保持 `Etc/GMT-8`）→ 最后仅改 PG 回 `'UTC'`。
4. **地区名对照双向交替（`t8_region_contrast_both_orders_{default,3.0,3.2}`，`category="business"`）**
   - 保留 `'Asia/Shanghai'` 对照，完整执行 `A → M → A` 与 `M → A → M` 双向交替，验证地区名与固定偏移在同日显示一致且互不串扰。
5. **非法时区设置、原值保留、双入口恢复与会话初值还原（`t8_invalid_timezone_recovery_{default,3.0,3.2}`，`category="business"`）**
   - 在固定偏移 `(Etc/GMT-8, +08:00)` 下：
     - PG `SET TIME ZONE 'Mars/Phobos'` → `PGRES_FATAL_ERROR`、`SQLSTATE == "22023"`、非空错误消息、无伪成功行/列/命令标签、`tx_status == "I"`；立即双端探针核 PG 原值 `Etc/GMT-8` / `08:00:00+08` 保留、MySQL `+08:00` / `08:00:00` 不受影响；在原连接 A 读 `public.t = [(1, 10)]`、在另一入口 M 读 `D.t = [(1, 10)]` 与 `E.t = [(1, 90)]`。
     - MySQL `SET time_zone = 'Mars/Phobos'` → `ok == False`、`error_code == 1298`、`sqlstate == "HY000"`、非空错误消息、无伪成功列/行；立即双端探针核 MySQL 原值 `+08:00` / `08:00:00` 保留、PG `Etc/GMT-8` / `08:00:00+08` 不受影响；在原连接 M 读 `D.t / E.t`、在另一入口 A 读 `public.t` 均恢复正常。
   - 在地区名 `'Asia/Shanghai'` 下同样复核 PG `SET TIME ZONE 'Mars/Phobos'` 报 `22023` 且保留 `'Asia/Shanghai'`。
   - 执行 `RESET TimeZone` 与 `SET time_zone = '+00:00'` 验证回到 `(UTC, +00:00)`，再恢复 MySQL 会话初始 `@@time_zone` 并回读确认。
6. **独立连接清理校验（`t8_independent_cleanup_verify`，`category="cleanup"`）**
   - `DROP TABLE IF EXISTS D.tz_probe` 并恢复 MySQL 初始 `time_zone`、关闭工作连接后，新建独立 PG 与 MySQL 连接核查：新 PG 会话 `SHOW TimeZone == 'UTC'`、`information_schema.tables` 确认 `D.tz_probe` 已消失、`public.t` 与 `D.t`（含 `COM_STMT_EXECUTE`）均为 `[(1, 10)]`、`E.t = [(1, 90)]`，标记全部 12 个业务用例清理已核验。
7. **双参考端真实重放与差分**
   - **PostgreSQL 18.4（`server_version_num = 180004`，隔离临时实例）**：双独立连接重放 `UTC`、`Etc/GMT-8`、`Etc/GMT+8`、`Asia/Shanghai` 与非法 `Mars/Phobos`（`22023`）及 `RESET TimeZone`，验证对端连接 `pg_ref_b` 始终隔离在 `UTC`；同时在 `posix_offset_sign_reference` 阶段记录 PG 18 对带引号纯偏移 `'-08:00'` → `+08`、`'+08:00'` → `-08` 的 POSIX 符号约定。本地与 PG 18.4 在 `SHOW TimeZone`、`ParameterStatus`、文本显示、二进制 8 字节 UTC 时刻（`0002ea2f52ba0000`）、7 项 `RowDescription` 字段与 `22023` 错误上**完全一致**（`exact_field_match = true`, `metadata_deltas = {}`）。因参考版本为 `180004` 而非目标 `180006`，记为 `non_target_version_replayed`，`full_diff_and_cleanup_unique = 0`。
   - **MySQL 8.0.46（隔离临时实例）**：双独立连接在专用库 `pg20_ref_t8_*` 与表 `tz_probe` 上重放 `+00:00` / `+08:00`、`COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE`、对端连接 `my_ref_b` 隔离、`Mars/Phobos`（`1298 / HY000`）与原值保留，并在 `finally` 还原时区、`DROP DATABASE IF EXISTS` 且查 `information_schema.schemata` 确认消失。值、错误码与核心列元数据（`catalog/table/org_table/name/org_name/type_code=7/charset=63/length=19/decimals=0`）全部一致；透明记录两项 wire 细微差异：
     - `ColumnDefinition41.flags`：本地为 `0`，MySQL 8.0.46 为 `128`（`BINARY_FLAG`）。
     - MySQL 8.0.46 `COM_STMT_EXECUTE` 对午夜 `00:00:00` 的 `TIMESTAMP` 采用 4 字节压缩编码（`pg20_coexist_common.py` 解码为 `'2026-01-01'`，脚本仅对 MySQL 参考端归一化为 `'2026-01-01 00:00:00'` 并保留 `raw_rows`），本地 AsterSQL 返回完整 7 字节 `'2026-01-01 00:00:00'`。

## 运行期实测证据（2026-12-30）

### 首次基线观测（补断言前）

- 槽位：`slot-1`（`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`）
- 退出码：`0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（`0.84s`）
- 发现：`task_id = "pg20_coexist_08_timezone"` 与 `rust_task_id = "pg20_08_timezone"` 不一致；PG 路径仅覆盖 `UTC` / `Asia/Shanghai` 地区名，缺少固定偏移输入及符号方向校验；缺少 `h.check` 计数（`assertion_count = 0`）、`record_stage` 阶段事件（`stage_event_count = 0`）、二进制 `timestamptz` 时刻校验、`RawPgWire` Describe 探测、双参考端真实重放与差分（`ref_replayed_unique = 0`）、会话上下文采证以及 `DROP TABLE tz_probe` 后的独立连接消失核验。
- 基线证据目录：`target/pg20-coexist-pg20_08_timezone-74137_58559_1-1798647059098/`

### 补断言与双参考复验执行记录

- 代码基线：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）
- Cargo 共享槽位：`slot-1`
- 绝对路径 `CARGO_TARGET_DIR`：`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`
- `PG_LIBPQ_LIBRARY`：`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq_version = 180000`）
- 参考环境：本机隔离临时目录 `/tmp/pg20_ref_t08.XXXXXX` 启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46（测试退出由 `trap` 停服并删除临时目录，已核验无临时目录残留及无 DSN/口令等敏感字段落盘）
- 实际命令（连续执行两轮）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_timezone -- --exact --nocapture --test-threads=1
  ```
- 退出码：`0`（Run 1 与同输入重复复验 Run 2 均退出码 `0`）
- Rust 测试数：`1 passed; 0 failed; 0 ignored; 1366 filtered out`（Run 1 耗时 `1.34s`；Run 2 耗时 `1.22s`）

### 有效计数、清理与缺口汇总（交大计划 21 消费）

| 指标 | Run 1 实测值 | Run 2（复验）实测值 | 说明 |
| --- | --- | --- | --- |
| `passed` / `unique` / `raw_case_records` | `15` / `15` / `15` | `15` / `15` / `15` | `duplicate_case_ids = []`（12 业务 + 2 wire describe 探测 + 1 独立清理校验） |
| 有效唯一业务场景数（`business_unique`） | `12` | `12` | 每协议模式（`default`/`3.0`/`3.2`）4 场景：固定偏移 A→M→A（含符号方向）、固定偏移 M→A→M、地区名双向对照、非法值与恢复 |
| 本地通过唯一业务数（`local_passed_unique`） | `12` | `12` | 全部 12 项本地跨方言断言通过 |
| 已重放双端参考唯一业务数（`reference_replayed_unique`） | `12` | `12` | PG 18.4 双连接 + MySQL 8.0.46 双连接重放与差分全部通过 |
| 非目标 PG 版本完整差分与清理数（`non_target_pg_diff_and_cleanup_unique`） | `12` | `12` | PG 18.4 + MySQL 8.0.46 差分及清理全通过 |
| 完整精确参考（PG 18.6 + MySQL 8）且清理通过数（`full_diff_and_cleanup_unique`） | `0` | `0` | 本机仅有 PG `180004`，缺失精确 PG `180006` |
| 阶段事件数（`stage_event_count`） | `50` | `50` | `events.jsonl` 共 65 行（50 stage + 15 case） |
| 实测断言数（`assertion_count`） | `7701` | `7701` | 由 `CoexistHarness.check` 真实累计 |
| 失败 / 超时 / 跳过 / 清理错误 | `0` / `0` / `0` / `0` | `0` / `0` / `0` / `0` | `failed = false`，`cleanup_errors = []` |
| 停服前资源归零期限与实测 | 期限 `5000ms` / 实测 `0ms` | 期限 `5000ms` / 实测 `0ms` | Run 1 `resource_counts = [0, 0, 0]`，Run 2 `[0, 0, 1]`，`copy_out_active_sessions = 0`，`table/query_guards = 0/0` |
| 停服后资源与双监听释放 | `[0, 0, 0]` / 双监听已关闭 | `[0, 0, 0]` / 双监听已关闭 | `pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 删除并查 `information_schema.schemata` 确认消失 |

### 缺口与上游发现（范围外建议）

1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：本机 Homebrew PostgreSQL 18 为 `18.4`（`180004`），已在 PG 18.4 与 MySQL 8.0.46 完成真实双端重放与差分；待提供 PostgreSQL `18.6`（`180006`）参考实例时用同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 12`。
2. **上游 PG `SET TIME ZONE '±HH:MM'` POSIX 符号方向缺口**：在真实 PG 18.4 上实测 `SET TIME ZONE '-08:00'` 为东八区（`2026-01-01 08:00:00+08`）、`SET TIME ZONE '+08:00'` 为西八区（`2025-12-31 16:00:00-08`），而 `pkg/server/pg_session.rs::SessionQuery::TimeZoneSet` 当前直接转发 `SET time_zone = '{target}'` 给 TiDB `RuntimeTimeZone::parse`（ISO 8601 符号方向），导致带引号纯偏移 `±HH:MM` 在 PG 入口下符号与 PG 18 相反（且 PG `SET TIME ZONE 'UTC-8'` / `SET TIME ZONE INTERVAL '+08:00'` / `SET TIME ZONE 8` 尚未支持）。本任务按并行写入隔离要求不改共享 Rust 生产文件，采用 PG 18 与 AsterSQL 双端严格一致的 IANA 固定偏移 `'Etc/GMT-8'`（东八区 `+08`，POSIX 符号）与 `'Etc/GMT+8'`（西八区 `-08`）完成本项验收，并将 `±HH:MM` POSIX 符号翻译归为上游 `pkg/server/pg_session.rs` 待修项。
3. **MySQL 侧两项非阻塞观察**：
   - `CreateAnalyzeSession` 测试存储下 MySQL `TIMESTAMP` 列 `ColumnDefinition41.flags = 0`（MySQL 8.0.46 为 `128 / BINARY_FLAG`）。
   - `CreateAnalyzeSession` 暂未实现 `UNIX_TIMESTAMP()` 标量函数（返回 `1105: unsupported scalar function UNIX_TIMESTAMP`），属函数子系统范围外。
4. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不替代 RealTiKV 持久化验证（范围外）。

### 脱敏原始证据索引

- 补断言前首次基线运行：`target/pg20-coexist-pg20_08_timezone-74137_58559_1-1798647059098/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 首次完整双端参考运行（Run 1）：`target/pg20-coexist-pg20_08_timezone-76803_58924_1-1798647425689/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`）
- 同输入重复复验运行（Run 2）：`target/pg20-coexist-pg20_08_timezone-76873_58940_1-1798647428438/`（含 `summary.json`、`events.jsonl`、`cleanup_report.json`，验证重复执行自动分配新目录与独立库且清理错误为 `0`）
