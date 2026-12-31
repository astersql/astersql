# Task 24: 活动取消期间另一入口服务 (`24-cancel`)

> **验证状态：本地与 PG 18.4 + MySQL 8.0.46 参考重放通过（待 PG 18.6 精确参考回归与统一基线提交）**

## 1. 任务范围与实测基线信息

- **来源任务**：`.plans/2026-12-30-postgresql18-双方言验收补证/24-活动取消期间另一入口服务.md`（承接大计划 20；消费 18 号 `COPY ... TO STDOUT` 三个确定性活动屏障与写阻塞接口，验证活动取消期间同进程 MySQL 入口持续正常服务、严格区分取消发出/主请求命中 `57014`/资源回收三事实、显式事务 `E` 与 `25P02` 及 `ROLLBACK` 恢复、未提交写入零泄漏与完成竞态单列不冒充命中）。
- **测试入口**：
  - Rust 集成测试：`pkg/server/pg_client_integration_test.rs::pg20_coexist_cancel`（经 `run_pg20_coexist_probe`）
  - Python 双入口脚本：`pkg/server/testdata/pg20_coexist_24_cancel.py`
  - 共享夹具库：`pkg/server/testdata/pg20_coexist_common.py`（复用 `pg16_libpq_common.py` 的真实 `libpq` 与 `MysqlWireClient`）
- **基线与存储模式**：
  - Git HEAD SHA：`08f434412c6e638fb60914344f44df5da19aabab`（工作区 `dirty`，含本轮补证与上游既有改动）
  - 存储模式：`CreateAnalyzeSession`（非 RealTiKV，RealTiKV 在范围外）
  - 真实 `libpq`：`180000`（`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`）
  - 参考端：
    - PostgreSQL 18.4（`server_version_num = 180004`，非目标 `180006`，隔离临时实例，已真实重放 `autocommit` + `explicit_tx` `COPY ... TO STDOUT` + `PQgetCancel`/`PQcancel` 并验证清理）
    - MySQL `8.0.46`（隔离临时实例，已真实重放 `COM_QUERY` + `COM_STMT` 并验证清理）
- **首次观测与补证发现**：
  - 首次基线运行旧脚本虽退出 0，但仅记录 `local_passed_unique = 8`（把 `cancel_baseline` 与 `cancel_final_health` 混计为业务场景）、`assertions = 0`、`stage_event_count = 0`、`ref_replayed_unique = 0`；未独立区分取消发出 / 主请求 `57014` 命中 / 资源回收三事实，未在 `PQcancel` 前通过服务端检查点强证 `M` 响应严格落在屏障活动窗口内，且在 `PQcancel` 后立即 `release_cancel_*` 存在放行竞态风险，亦缺少 `explicit_tx` 恢复中的独立连接 `A2` 新查询与单轮 `wait_pg_idle` 回收核验。
  - 补证改动：
    1. Rust 侧（`pkg/server/pg_client_integration_test.rs`）：为 `Pg20CoexistFixtureKind::Cancel` 透传 `PG20_CANCEL_POLICY_VERSION` 与 `PG20_CANCEL_RECLAIM_DEADLINE_MS`（`5000`）；在 `arm_cancel_*`（及 `arm_disc_*`）中先显式 `active_barrier = None; active_write_block = None;` 再安装新守卫；拆分任务 24 专属 `wait_cancel_*`、`confirm_cancel_still_paused_*`、`release_cancel_*`、`verify_cancel_reclaimed_*` 分支并通过 `record_rust_cp` 落盘 `rust_checkpoints.jsonl`（每轮 30 条快照）。
    2. 实测 `CopyOutWriteBlockGuard(CleanBoundary)` 记账语义：拦截第 1 条 `d` 帧第 0 字节时，`copy_out_accounting_snapshot()` 已将第 1 行计入 `active_rows_emitted == 1`、`active_writing_frames == 1`、`active_writing_partial_frames == 0`、`active_in_flight_bytes == 84`，而客户端 `PQgetCopyData` 实际收到 `0` 行；断言已按真实记账对齐。
    3. Python 侧（`pkg/server/testdata/pg20_coexist_24_cancel.py`）：`cancel_baseline` 归类 `setup`、`cancel_final_health` 归类 `health`、6 个取消场景归类 `business`；在 `PQcancel` 后先 `worker.join` 等待 `CancelRequest` 自身唤醒屏障返回 `57014` 再释放守卫；补齐双向身份校验、`M` 持久化 `connection_id` 与 0 错误追踪、窗口时间边界断言、`A2` 独立连接验证及 PG 18.4 / MySQL 8.0.46 真实参考重放。

## 2. 冻结输入与双入口拓扑

- **同实例双 listener**：同一 `Server` 实例通过 `start_client_server(domain, Some(0))` 暴露 PostgreSQL 与 MySQL 两个临时 TCP listener，共享 `CanonicalConnectionDomain` / `Domain`。
- **唯一夹具对象**（由 Rust 侧预创建，清理守卫在首个 `CREATE` 前登记，每轮结束事务外 `DROP DATABASE` 并核查 `information_schema.schemata` 消失）：
  - 库 `D`（`db_d`，PG `public` schema 映射至 MySQL `D`）：
    - `t(id INT PRIMARY KEY, v INT)`，初态 `(1, 10)`
    - `t_null(id INT PRIMARY KEY, v INT, note VARCHAR(32))`，初态 `(1, 10, NULL)`
    - `bulk_cancel(id INT PRIMARY KEY, payload VARCHAR(128))`，60 行：`id = 1..=60`，`payload = format!("cancel_{id:04}_" + "c"*64)`
  - 哨兵库 `E`（`db_e`）：`t(id INT PRIMARY KEY, v INT)`，初态 `(1, 90)`。
- **冻结期限与策略**（由 `crate::pg_copy::PG_FROZEN_COPY_OUT_BUDGET_SPEC` 透传）：
  - `policy_version = "pg18-lifecycle-task36-v1"`
  - `resource_reclaim_deadline_ms = 5000`
- **双入口连接分工**：
  - PG 主连接 `A`：真实 `libpq` 在 6 个场景交替覆盖 `3.0` 与 `3.2`（基线与终态健康额外覆盖 `default`），设 `READ COMMITTED`，工作线程执行 `COPY public.bulk_cancel TO STDOUT`（`PQexec` -> `PGRES_COPY_OUT` -> `PQgetCopyData` -> 收尽全部 `PQgetResult`）；
  - PG 取消路径：主线程提前调用 `PQgetCancel(conn_a)`（**严禁打印或落盘 `cancel_key`**），在服务端确认仍停在屏障且 `M` 完成期间读后，调用线程安全 `PQcancel` 经独立 TCP 连接发出真实 `CancelRequest`；
  - PG 独立连接 `A2`：验证显式事务 `E` 状态回滚前不泄漏未提交 `v = 14`，以及取消/回滚后新 PG 连接服务正常；
  - MySQL 持久化连接 `M`：全程不断开（`connection_id = 1` 不漂移、`error_count == 0`），`READ-COMMITTED` + `autocommit = 1`，覆盖 `COM_QUERY` 与 `COM_STMT_PREPARE`/`COM_STMT_EXECUTE`/`COM_STMT_CLOSE`。

> **路径边界声明**：本任务消费的 3 个确定性活动屏障仅覆盖 `COPY ... TO STDOUT`（`pkg/server/pg_copy.rs`）；非 COPY 普通 `SELECT` 活动取消屏障由上游 18 号单列跟踪，**不得将 COPY 路径结论外推至普通 SELECT**。

## 3. 消费的 18 号屏障与 Checkpoint 契约

覆盖 3 个确定性服务端活动屏障 × 2 种事务模式（`autocommit`、`explicit_tx`），共 6 个唯一业务场景：
- `materialize` -> `CopyOutBarrierPoint::ActiveReadBeforeFirstBatch`（真实执行物化前暂停，客户端已收 `0` 行）
- `after_row` -> `CopyOutBarrierPoint::AfterRowEmitted { after_rows: 5 }`（已发 5 行完整 `d` 帧后暂停，客户端已收 `5` 行）
- `blocked_send` -> `CopyOutWriteBlockGuard(CopyOutWriteBlockMode::CleanBoundary)`（第 1 条 `d` 帧 `written == 0` 干净帧边界阻塞，客户端已收 `0` 行）

每个 `(stage, tx_mode)` 依次执行 5 个 Rust <-> Python 精确检查点（6 × 5 = 30 个）：
1. `arm_cancel_{stage}_{tx_mode}`：先置空旧守卫再安装目标屏障/写阻塞并重置峰值。
2. `wait_cancel_{stage}_{tx_mode}`：确认命中屏障，校验 `active_sessions >= 1`、`active_executing_queries >= 1`、`open_table_guards >= 1` 及阶段行/帧记账，记录 `barrier_entered_ts_ms`。
3. `confirm_cancel_still_paused_{stage}_{tx_mode}`：`M` 完成 `D.t_null`（`COM_QUERY` + `COM_STMT`）、`D.t` (`10`)、`E.t` (`90`) 全部读取后、发出 `PQcancel` 之前，Rust 再次核验目标屏障仍持有且状态未漂移，结合时间轴断言 `window_start_ts_ms >= barrier_entered_ts_ms` 且 `window_end_ts_ms <= still_paused_ts_ms`。
4. `release_cancel_{stage}_{tx_mode}`：`PQcancel` 发出并经 `worker.join` 确认主请求被取消唤醒返回 `57014` 后（或异常清理路径），安全释放 Rust 守卫。
5. `verify_cancel_reclaimed_{stage}_{tx_mode}`：`PQfreeCancel` 释放取消对象、关闭 `conn_a`/`conn_a2` 后，Rust 调用 `wait_pg_idle` 在 `5000 ms` 冻结期限内核验 `active == 0`、`sockets == 0`、`running_workers == 0`、`open_contexts == 0`、`active_executing_queries == 0`、`copy_out_active_sessions == 0`、`active_buffered_bytes == 0`、`active_in_flight_bytes == 0`、`active_output_bytes == 0`、`active_writing_frames == 0`、`current_write_stall_nanos == 0` 及 table/query guards 全部归零。

## 4. 实测验证记录与证据索引

### 4.1 执行命令与槽位记录

- **执行命令**（仓库根目录，带隔离临时 PG 18.4 + MySQL 8.0.46 参考实例与 `PG_LIBPQ_LIBRARY=/opt/homebrew/opt/libpq/lib/libpq.5.dylib`）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_cancel -- --exact --nocapture --test-threads=1
  ```
- **第 1 次完整验证**（补证修复后首次复验）：
  - 槽位：`slot-2`（`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-2`）
  - 退出码：`0`；测试数：`1 passed; 0 failed; 0 ignored`（耗时 `1.64s`）
  - 证据目录：`target/pg20-coexist-pg20_24_cancel-88847_60200_1-1798648402426`
    - `summary.json` / `events.jsonl`（40 条）/ `rust_checkpoints.jsonl`（30 条）/ `cleanup_report.json`
- **第 2 次同输入重复验证**（验证新唯一证据目录与独立对象可重复性）：
  - 槽位：`slot-2`（`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-2`）
  - 退出码：`0`；测试数：`1 passed; 0 failed; 0 ignored`（耗时 `1.37s`）
  - 证据目录：`target/pg20-coexist-pg20_24_cancel-88968_60246_1-1798648404548`
    - `summary.json` / `events.jsonl`（40 条）/ `rust_checkpoints.jsonl`（30 条）/ `cleanup_report.json`

### 4.2 场景统计与关键观测指标（来自第 1 次证据目录）

- **唯一场景计数**：
  - `raw_case_records = 8`、`unique = 8`、`duplicate_case_ids = []`（`setup = 1`, `business = 6`, `health = 1`）
  - `local_passed_unique = 6`（全部 6 个 `cancel_{materialize,after_row,blocked_send}_{autocommit,explicit_tx}` 业务场景）
  - `reference_replayed_unique = 6`（PG 18.4 与 MySQL 8.0.46 `replayed_cases` 均含全部 6 项业务场景）
  - `non_target_pg_diff_and_cleanup_unique = 6`
  - `full_diff_and_cleanup_unique = 0`（因本机 PG 参考为 `180004` 非目标 `180006`，防伪报守卫如实置 0）
  - `stage_event_count = 32`、`assertion_count = 2629`、`completion_races = []`、`cleanup_errors = []`、`failed = false`
- **6 个业务场景实测明细**（`M` 全程 `connection_id = 1`、`97` 次查询、`0` 错误、`COM_PING` OK）：
  - `cancel_materialize_autocommit`（`3.0`）：`rows = 0`、`SQLSTATE = 57014`、`post_tx = I`、`PQcancel = 6.367 ms`、`M D.t_null (before/during/after) = 0.703 / 0.470 / 0.635 ms`、`inside_window = true`、单轮回收 `22 ms`（期限 `5000 ms`）。
  - `cancel_materialize_explicit_tx`（`3.2`）：`rows = 0`、`SQLSTATE = 57014`、`post_tx = E` -> Simple/Extended(`Sync`)/Prepared 均 `25P02` 保持 `E` -> `M` 与 `A2` 读 `D.t = 10`（未泄漏 `14`）-> `ROLLBACK` 恢复 `I`、`A`/`A2` 读 `10`、`PQcancel = 14.598 ms`、`M D.t_null = 0.554 / 0.402 / 0.644 ms`、`inside_window = true`、回收 `22 ms`。
  - `cancel_after_row_autocommit`（`3.2`）：`rows = 5`、`SQLSTATE = 57014`、`post_tx = I`、`PQcancel = 4.726 ms`、`M D.t_null = 0.428 / 0.448 / 0.688 ms`、`inside_window = true`、回收 `18 ms`（`peak_out = 395`）。
  - `cancel_after_row_explicit_tx`（`3.0`）：`rows = 5`、`SQLSTATE = 57014`、`post_tx = E` -> `25P02`（`Sync` 保持 `E`）-> `ROLLBACK` 恢复 `I`、`A`/`A2` 读 `10`、`PQcancel = 4.686 ms`、`M D.t_null = 0.393 / 0.424 / 0.670 ms`、`inside_window = true`、回收 `22 ms`（`peak_out = 395`）。
  - `cancel_blocked_send_autocommit`（`3.0`）：`rows = 0`、`SQLSTATE = 57014`、`post_tx = I`、`PQcancel = 2.253 ms`、`M D.t_null = 0.546 / 0.591 / 0.804 ms`、`inside_window = true`、回收 `22 ms`（`peak_out = 79`）。
  - `cancel_blocked_send_explicit_tx`（`3.2`）：`rows = 0`、`SQLSTATE = 57014`、`post_tx = E` -> `25P02`（`Sync` 保持 `E`）-> `ROLLBACK` 恢复 `I`、`A`/`A2` 读 `10`、`PQcancel = 13.837 ms`、`M D.t_null = 0.566 / 0.407 / 0.735 ms`、`inside_window = true`、回收 `22 ms`（`peak_out = 79`）。
- **参考端比对与差异记录**：
  - **PostgreSQL 18.4 (`180004`)**：在独立临时 schema 中真实重放 `autocommit` 与 `explicit_tx` 下的 `COPY ... TO STDOUT` + `PQgetCancel`/`PQcancel`（经 `pg_stat_activity` 确定性同步），`57014`、`I`/`E` 转换、`25P02`、`Sync` 保持 `E`、`ROLLBACK` 恢复、`t` 行值与列元数据（`name`/`oid`/`size`/`mod`/`format`）全部一致；临时 schema 已 `DROP CASCADE` 并经 `information_schema.schemata` 核验消失。
  - **MySQL 8.0.46**：在独立临时库中真实重放 `D.t_null`（`COM_QUERY` 与 `COM_STMT_EXECUTE` 返回 `[["1", "10", None]]`）、`D.t`（`10`）、`E.t`（`90`），值与列名/`type_code`/`decimals` 一致；如实记录 2 项协议元信息差异：`id.flags` 本地 `4099` vs MySQL 8.0.46 `20483`（MySQL 含 `PART_KEY_FLAG` `0x4000`），`note.charset` 本地 `46`（`utf8mb4_bin`）vs MySQL 8.0.46 `45`（`utf8mb4_0900_ai_ci`）；临时库已 `DROP DATABASE` 并核验消失。

## 5. 清理证据与已知缺口

- **清理验证**（`cleanup_report.json`）：
  - 停服前收敛耗时 `0 ms`（期限 `5000 ms`），`resource_counts = [0, 0, 0]`、`running_workers = 0`、`open_contexts = 0`、`active_executing_queries = 0`、`copy_out_active_sessions = 0`、`copy_out_active_buffered_bytes = 0`、`copy_out_active_output_bytes = 0`、`copy_out_open_table_guards = 0`、`copy_out_open_query_guards = 0`。
  - 登记的 2 个临时库 `db_d` / `db_e`（含 4 张表）均已删除并经 `information_schema.schemata` 核验消失。
  - 停服后 `post_close_resource_counts = [0, 0, 0]`、`pg_listener_closed = true`、`mysql_listener_closed = true`、`cleanup_errors = []`。
  - 脱敏核查：2 轮全部证据文件不含 `PG18_REFERENCE_DSN`、口令或 `cancel_key`；Cargo 槽位锁与 `/tmp/pg20_ref_t24.*` 临时目录均已清理。
- **已知缺口（交给大计划 21 汇总）**：
  1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：需在具备 PostgreSQL 18.6 精确参考实例的环境复跑以闭合 `full_diff_and_cleanup_unique`（当前 `0 / 6`，非目标 18.4 差分已闭合 `6 / 6`）。
  2. `ordinary_select_active_cancel_barrier`：非 COPY 普通 `SELECT` 活动取消屏障由上游 18 号单列跟踪，不从 `COPY OUT` 外推。
  3. 当前使用默认测试存储 `CreateAnalyzeSession`；RealTiKV 场景按计划在范围外。
  4. 提交状态：未创建提交（`pkg/server/pg_client_integration_test.rs` 在本任务开始前已携带大量未提交脏改，`pkg/server/testdata/pg20_coexist_24_cancel.py` 与 `docs/rust/pg20-coexist/24-cancel.md` 在本任务开始前均为未跟踪文件，按 `plan.md` 与 `do-task-plans` 禁止误提交混脏或既有未跟踪整文件；待统一基线整理后提交）。
