# Task 23: 超限拒绝期间另一入口服务 (`23-limit`)

> **验证状态：本地与 PG 18.4 + MySQL 8.0.46 参考重放通过（待 PG 18.6 精确参考回归与统一基线提交）**

## 1. 任务范围与实测基线信息

- **来源任务**：`.plans/2026-12-30-postgresql18-双方言验收补证/23-超限拒绝期间另一入口服务.md`（承接大计划 20；消费 18 号已冻结的 `CopyOutBudget::max_total_output_bytes` 累计输出预算 `L` 及安全帧错误拒绝契约，验证超限拒绝期间同进程 MySQL 入口持续正常服务、无截断伪成功及额度释放后恢复与资源归基线）。
- **测试入口**：
  - Rust 集成测试：`pkg/server/pg_client_integration_test.rs::pg20_coexist_limit`（经 `run_pg20_coexist_probe`）
  - Python 双入口脚本：`pkg/server/testdata/pg20_coexist_23_limit.py`
  - 共享夹具库：`pkg/server/testdata/pg20_coexist_common.py`（复用 `pg16_libpq_common.py` 的真实 `libpq` 与 `RawPgWire`，以及真实 `MysqlWireClient`）
- **基线与存储模式**：
  - Git HEAD SHA：`08f434412c6e638fb60914344f44df5da19aabab`（工作区 `dirty`，含本轮补证与上游既有改动）
  - 存储模式：`CreateAnalyzeSession`（非 RealTiKV，RealTiKV 在范围外）
  - 真实 `libpq`：`180000`（`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`）
  - 参考端：
    - PostgreSQL 18.4（`server_version_num = 180004`，非目标 `180006`，隔离临时实例，已真实重放并验证清理）
    - MySQL `8.0.46`（隔离临时实例，已真实重放并验证清理）
- **首次观测发现与修复**：
  - 首次运行旧夹具在 `budget_over` 触发 `AssertionError: 3.0: fake CopyDone emitted under over-budget rejection`。
  - 根因为 `pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe` 对 `budget_guard` 直接覆盖赋值 `budget_guard = Some(service.install_copy_out_budget_for_test(...))`，按 Rust 求值与 Drop 顺序先安装新预算、再 Drop 旧 `CopyOutBudgetGuard`，导致旧守卫的 `Drop` 把刚刚安装的预算回写为前值（`budget_exact` 退回默认 256 MiB、`budget_over` 退回 `L + 1`）。
  - 修复：在所有预算切换检查点先显式 `budget_guard = None;` 释放旧守卫再安装新守卫；并补齐固定预算 `L`、末行调整 `L-1`/`L`/`L+1` 与 `AfterRowEmitted(9)` 前缀活动屏障、Rust 活动/回收/拒绝增量核验及双端参考重放。

## 2. 冻结输入与预算口径

- **同实例双 listener**：同一 `Server` 实例通过 `start_client_server(domain, Some(0))` 暴露 PostgreSQL 与 MySQL 两个临时 TCP listener，共享 `CanonicalConnectionDomain` / `Domain`。
- **唯一夹具对象**（由 Rust 侧预创建，清理守卫在首个 `CREATE` 前登记，每轮结束事务外 `DROP DATABASE` 并核查 `information_schema.schemata` 消失）：
  - 库 `D`（`db_d`，PG `public` schema 映射至 MySQL `D`）：
    - `t(id INT PRIMARY KEY, v INT)`，初态 `(1, 10)`
    - `t_null(id INT PRIMARY KEY, v INT, note VARCHAR(32))`，初态 `(1, 10, NULL)`
    - `bulk_limit(id INT PRIMARY KEY, payload VARCHAR(64))`，10 行：前 9 行 `id = 1..=9` 固定为 `format!("{id:02}_" + "a"*30)`（每行 text COPY 负载 `36` 字节，9 行前缀固定 `324` 字节）；第 10 行初态 `10_` + `"a"*30`（`37` 字节），总计 `L = 361` 字节。
  - 哨兵库 `E`（`db_e`）：`t(id INT PRIMARY KEY, v INT)`，初态 `(1, 90)`。
- **消费的 18 号冻结预算与口径**（由 Rust 直接从 `crate::pg_copy::PG_FROZEN_COPY_OUT_BUDGET_SPEC` 透传至 Python 环境变量）：
  - `policy_version = "pg18-lifecycle-task36-v1"`
  - `CopyOutBudget::max_total_output_bytes`：单条 `COPY ... TO STDOUT` 累计 `CopyData` (`d`) 载荷字节上限。
  - `L = 361`（`PG20_LIMIT_BYTES`），前缀 9 行固定 `324` 字节（`PG20_LIMIT_PREFIX_ROWS = 9`、`PG20_LIMIT_PREFIX_BYTES = 324`）。
  - 固定预算 `L = 361` 下仅调整末行 `id = 10` 载荷构造边界：
    - `L - 1 = 360` 字节（`id = 10` 为 `10_` + `"a"*29`，36 字节，SHA-256 `39882058eba3dc9012450ecd818853ab8ea6c41175be1b80e3cbb79029f00671`）
    - `L = 361` 字节（`id = 10` 为 `10_` + `"a"*30`，37 字节，SHA-256 `e025970ab063225c5147c30df2eb037761a8b02069fde4bc42e57999b2e992d2`）
    - `L + 1 = 362` 字节（`id = 10` 为 `10_` + `"a"*31`，38 字节，SHA-256 `b233a437e773903975470ec43129d43cae49c608dce03f043cc51ed13e83b18e`）
  - `resource_reclaim_deadline_ms = 5000`、`default_max_total_output_bytes = 268435456`（256 MiB）、`max_buffered_bytes = 8388608`（8 MiB）。
- **会话与协议路径**：
  - PG：`READ COMMITTED`；覆盖 Raw PG Wire `3.0` / `3.2` 的 `COPY public.bulk_limit TO STDOUT`，以及 `libpq` `default` / `3.0` / `3.2` 的 Simple、`PQexecParams`、`PQprepare`/`PQdescribePrepared`/`PQexecPrepared`。
  - MySQL：保持**同一条持久化连接 `M`** 贯穿全部阶段（全程校验 `connection_id` 不漂移、`error_count == 0`），`READ-COMMITTED` + `autocommit = 1`，覆盖 `COM_QUERY` 与 `COM_STMT_PREPARE`/`COM_STMT_EXECUTE`/`COM_STMT_CLOSE`。

> **路径边界声明**：本任务消费的单项累计输出预算 `L` 仅覆盖 `COPY ... TO STDOUT` 的 `CopyOutBudget::max_total_output_bytes`；普通 `SELECT` 累计输出预算由上游 18 号单列跟踪，**不得将 COPY 路径结论外推至普通 SELECT**。

## 3. 屏障、预算边界与 Checkpoint 契约

消费接口：`CopyOutBudget { max_total_output_bytes, ..default() }`、`service.install_copy_out_budget_for_test(...)`、`install_copy_out_barrier(Some("bulk_limit"), CopyOutBarrierPoint::AfterRowEmitted { after_rows: 9 })`、`service.lifecycle_resource_snapshot()`、`service.copy_out_accounting_snapshot()`、`service.resource_counts()`。

每轮（包括原变预算控制组与固定预算 `L` 边界组）均按以下严格时序执行并落盘 `rust_checkpoints.jsonl`：
1. **原变预算控制组**（`limit_control_vary_budget_{3.0,3.2}`）：固定载荷 `L = 361`，依次安装 `budget_under`（`L + 1 = 362`）、`budget_exact`（`L = 361`）、`budget_over`（`L - 1 = 360`），每轮均挂 `AfterRowEmitted(9)` 屏障后恢复 `budget_restore`。
2. **固定预算 `L` 边界组**（`budget_fixed_l_install` 一次锁定 `max_total_output_bytes = 361` 贯穿全部三轮，仅通过独立短连接调整第 10 行载荷）：
   - `arm_limit_barrier_{tag}`：确认预算守卫在位并安装 `AfterRowEmitted { after_rows: 9 }`（目标 `bulk_limit`）。
   - `limit_prefix_paused_{tag}`：PG 发完 `H` 及前 9 行 `d`（`324` 字节）后命中屏障；Rust 核验 `active_sessions >= 1`、`active_executing_queries >= 1`、`active_rows_emitted == 9`、`active_output_bytes == 324`，并记录放行前 `rejected_total`。
   - **活动窗口内 `M` 真实回读**：持久化 `M` 完成 3 次 `COM_QUERY` + 1 次 `COM_STMT_EXECUTE` 读 `D.t_null` (`[["1", "10", None]]` + 11 字段 `ColumnDefinition41`)，以及 `D.t` (`10`) 和 `E.t` (`90`)。
   - `limit_prefix_still_paused_{tag}`：在放行屏障前，Rust 再次核验 `active_barrier.is_some()`、`active_rows_emitted == 9`、`active_output_bytes == 324`、`active_executing_queries >= 1`，证明 `M` 严格在末行判定窗口内完成而非结束后才读。
   - `release_limit_barrier_{tag}`：放行屏障进入第 10 行预算判定：
     - `limit_fixed_l_minus_1_{3.0,3.2}`（`360` 字节）：成功返回第 10 行、`c`、`C(COPY 10)`、`Z(I)`，SHA-256 与 PG 18.4 一致。
     - `limit_fixed_l_exact_{3.0,3.2}`（`361` 字节）：成功返回第 10 行、`c`、`C(COPY 10)`、`Z(I)`，SHA-256 与 PG 18.4 一致。
     - `limit_fixed_l_plus_1_{3.0,3.2}`（`362` 字节）：在第 10 行发送前于安全帧边界拒绝，已发 `9` 行 / `324 < 361` 字节，收到 `ErrorResponse(C=54000, M="COPY output exceeds maximum allowed total bytes")` + `Z(I)`，零 `CopyDone` (`c`)、零 `CommandComplete` (`C`)、零意外 EOF，且同 PG 连接紧随 `SELECT v FROM public.t WHERE id = 1` 仍返回 `10`。
   - `verify_limit_round_reclaimed_{tag}`：关闭本轮 PG 连接后在 `5000ms` 期限内经 `wait_pg_idle` 核验全部资源与 guards 归零，且核验超限轮次 `rejected_delta >= 1`、非超限轮次 `rejected_delta == 0`。
3. **额度释放后恢复**（`budget_restore` -> `limit_post_restore_recovery_{3.0,3.2}`）：
   - 释放预算守卫并核验资源归零后，对**仍保持 `L + 1 = 362` 字节的原表**在 `3.0`/`3.2` 直接重跑 `COPY public.bulk_limit TO STDOUT`，验证此前被拒的超限请求立即可完整成功（10 行、`362` 字节、SHA-256 与 PG 18.4 一致）；随后将第 10 行恢复回 `L = 361` 并复验 `COPY`、新 `libpq` (`default`/`3.0`/`3.2`) Simple/Extended/Prepared `SELECT` 及持久化 `M` 与 `COM_PING` 全部通过。

## 4. 实测验证记录与证据索引

### 4.1 执行命令与槽位记录

- **执行命令**（仓库根目录，带隔离临时 PG 18.4 + MySQL 8.0.46 参考实例与 `PG_LIBPQ_LIBRARY=/opt/homebrew/opt/libpq/lib/libpq.5.dylib`）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_limit -- --exact --nocapture --test-threads=1
  ```
- **第 1 次完整验证**（修复与补齐断言后首次复验）：
  - 槽位：`slot-1`（`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`）
  - 退出码：`0`；测试数：`1 passed; 0 failed; 0 ignored`（耗时 `1.60s`）
  - 证据目录：`target/pg20-coexist-pg20_23_limit-79365_59252_1-1798647631390`
    - `summary.json` / `events.jsonl` / `rust_checkpoints.jsonl`（66 条）/ `cleanup_report.json`
- **第 2 次同输入重复验证**（验证唯一证据目录与独立对象可重复性）：
  - 槽位：`slot-1`（`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`）
  - 退出码：`0`；测试数：`1 passed; 0 failed; 0 ignored`（耗时 `1.36s`）
  - 证据目录：`target/pg20-coexist-pg20_23_limit-79686_59285_1-1798647633481`

### 4.2 场景统计与关键观测指标（来自第 1 次证据目录）

- **唯一场景计数**：
  - `raw_case_records = 12`、`unique = 12`、`duplicate_case_ids = []`（`setup = 1`, `business = 10`, `health = 1`）
  - `local_passed_unique = 10`（`limit_control_vary_budget_{3.0,3.2}`、`limit_fixed_l_minus_1_{3.0,3.2}`、`limit_fixed_l_exact_{3.0,3.2}`、`limit_fixed_l_plus_1_{3.0,3.2}`、`limit_post_restore_recovery_{3.0,3.2}`）
  - `reference_replayed_unique = 10`（PG 18.4 与 MySQL 8.0.46 `replayed_cases` 均含全部 10 项业务场景）
  - `non_target_pg_diff_and_cleanup_unique = 10`
  - `full_diff_and_cleanup_unique = 0`（因本机 PG 参考为 `180004` 非目标 `180006`，防伪报守卫如实置 0）
  - `stage_event_count = 48`、`assertion_count = 5135`、`cleanup_errors = []`、`failed = false`
- **固定预算 `L = 361` 边界实测**：
  - `L - 1 = 360`（`3.0` / `3.2`）：均在屏障内完成 `M` 3 次普通读 + 1 次准备读（`0.42–0.61 ms`），放行后完整返回 10 行 / `360` 字节（SHA-256 与 PG 18.4 一致），`rejected_delta = 0`，资源在 `16 / 22 ms` 归零。
  - `L = 361`（`3.0` / `3.2`）：均在屏障内完成 `M` 读（`0.40–0.64 ms`），放行后完整返回 10 行 / `361` 字节（SHA-256 与 PG 18.4 一致），`rejected_delta = 0`，资源在 `18 / 18 ms` 归零。
  - `L + 1 = 362`（`3.0` / `3.2`）：均在屏障内完成 `M` 读（`0.41–0.71 ms`），放行后在第 10 行发送前安全拒绝（已发 9 行 / `324` 字节，`SQLSTATE = 54000`，`Z(I)`，无 `c`/`C`、无意外 EOF），同 PG 连接 `SELECT` 仍返回 `10`，`rejected_delta = 1`，资源在 `20 / 20 ms` 归零。
- **原变预算控制组实测**：
  - `budget_under`（`362`）、`budget_exact`（`361`）均成功返回 `361` 字节（`rejected_delta = 0`）；`budget_over`（`360`）在屏障内完成 `M` 读（`0.40–0.62 ms`）后安全拒绝（`324` 字节、`54000`、`rejected_delta = 1`，资源在 `16 / 22 ms` 归零）。
- **额度释放恢复实测**：
  - `budget_restore` 后，此前被拒的 `L + 1 = 362` 字节 `COPY` 在 `3.0` 与 `3.2` 均完整成功；恢复第 10 行后 `L = 361` 字节 `COPY`、新 `libpq` (`default`/`3.0`/`3.2`) Simple/Extended/Prepared `SELECT` 及原 `M`（`0.51–0.71 ms`、`COM_PING` OK）全部通过。
- **参考端比对与差异记录**：
  - **PostgreSQL 18.4 (`180004`)**：`t`（Simple / Extended 值与 `name`/`oid`/`size`/`mod`/`format`）及 `COPY bulk_limit TO STDOUT` 在 `L-1`（`360` 字节）、`L`（`361` 字节）、`L+1`（`362` 字节）三种末行载荷下的 `COPY 10` 与 SHA-256 全部逐字节一致；临时 schema 已 `DROP CASCADE` 并确认消失。超限阈值 `L` 本身为 AsterSQL 本地 18 号预算契约，不要求上游 PG 触发该本地限额。
  - **MySQL 8.0.46**：`D.t_null`（`COM_QUERY` 与 `COM_STMT_EXECUTE` 返回 `[["1", "10", None]]`）、`D.t`（`10`）、`E.t`（`90`）值与列名/`type_code`/`decimals` 一致；如实记录两项协议元信息差异：`id.flags` 本地 `4099` vs MySQL 8.0.46 `20483`（MySQL 带 `PART_KEY_FLAG` `0x4000`），`note.charset` 本地 `46`（`utf8mb4_bin`）vs MySQL 8.0.46 `45`（`utf8mb4_0900_ai_ci`）；临时库已 `DROP DATABASE` 并确认消失。

## 5. 清理证据与已知缺口

- **清理验证**（`cleanup_report.json`）：
  - 停服前收敛耗时 `0 ms`（期限 `5000 ms`），`resource_counts = [0, 0, 0]`、`running_workers = 0`、`open_contexts = 0`、`active_executing_queries = 0`、`copy_out_active_sessions = 0`、`copy_out_active_buffered_bytes = 0`、`copy_out_active_output_bytes = 0`、`copy_out_open_table_guards = 0`、`copy_out_open_query_guards = 0`。
  - 登记的 2 个临时库 `db_d` / `db_e`（含 4 张表）均已删除并经 `information_schema.schemata` 核验消失。
  - 停服后 `post_close_resource_counts = [0, 0, 0]`、`pg_listener_closed = true`、`mysql_listener_closed = true`、`cleanup_errors = []`。
  - 脱敏核查：全部证据文件不含 `PG18_REFERENCE_DSN`、口令或 `cancel_key`。
- **已知缺口（交给大计划 21 汇总）**：
  1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：需在具备 PostgreSQL 18.6 精确参考实例的环境复跑以闭合 `full_diff_and_cleanup_unique`（当前 `0 / 10`，非目标 18.4 差分已闭合 `10 / 10`）。
  2. `ordinary_select_cumulative_output_budget`：普通 `SELECT` 累计输出预算由上游 18 号单列跟踪，不从 `COPY OUT` 外推。
  3. 当前使用默认测试存储 `CreateAnalyzeSession`；RealTiKV 场景按计划在范围外。
