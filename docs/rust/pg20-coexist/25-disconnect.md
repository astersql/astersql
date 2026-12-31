# Task 25: 连接关闭断连期间另一入口服务 (`25-disconnect`)

> **验证状态：本地与 PG 18.4 + MySQL 8.0.46 参考重放通过（待 PG 18.6 精确参考回归与统一基线提交）**

## 1. 任务范围与实测基线信息

- **来源任务**：`.plans/2026-12-30-postgresql18-双方言验收补证/25-连接关闭断连期间另一入口服务.md`（承接大计划 20；18 号主责断连屏障/资源回收，12 号主责断连回滚；本任务仅关闭 PG 连接，绝不混入全停服 `server.close()` 验收，全停服仅在 Rust 最终清理阶段执行）。
- **测试入口**：
  - Rust 集成测试：`pkg/server/pg_client_integration_test.rs::pg20_coexist_disconnect`（经 `run_pg20_coexist_probe`）
  - Python 双入口脚本：`pkg/server/testdata/pg20_coexist_25_disconnect.py`
  - 共享夹具库：`pkg/server/testdata/pg20_coexist_common.py`（复用 `pg16_libpq_common.py` 的真实 `libpq` / `RawPgWire` 与 `MysqlWireClient`）
- **基线与存储模式**：
  - Git HEAD SHA：`08f434412c6e638fb60914344f44df5da19aabab`（工作区 `dirty`，含本轮补证与上游既有改动）
  - 存储模式：`CreateAnalyzeSession`（非 RealTiKV，RealTiKV 在范围外）
  - 真实 `libpq`：`180000`（`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`）
  - 参考端：
    - PostgreSQL 18.4（`server_version_num = 180004`，非目标 `180006`，隔离临时实例，已真实重放 `normal_terminate`、`abnormal_eof`、`active_copy` 断连回滚与新连接 `A2` 验证并完成清理）
    - MySQL `8.0.46`（隔离临时实例，已真实重放 `COM_QUERY` + `COM_STMT` 并完成清理）
- **首次观测与补证发现**：
  - 首次基线运行旧脚本虽退出 0（证据 `target/pg20-coexist-pg20_25_disconnect-92276_60746_1-1798648687955`），但存在 5 项实质缺陷：
    1. `normal_terminate` 及 3 个活动 COPY OUT 断连场景的 `during` 读均发生在关闭 PG 连接**之前**，而非断开已生效且清理尚未完成的真实回收窗口内；
    2. `abnormal_eof` 未在服务端同步确认断开已生效且清理未完，存在竞态；活动断连关闭后直接手工 `release_tx` 释放屏障，未验证真实对端 EOF（`!socket.is_peer_alive()`）自主唤醒并回收；
    3. `wait_pg_idle` 未核查 `workers`、`finished_worker_handles`、`pending_join_workers`、`completed_workers == joined_workers`、`reaped_workers`、`allocated_connection_ids`、`objects` 及 `admission` 归零，且 `arm_disc_*`/`wait_disc_*`/`release_disc_*` 未落盘 `rust_checkpoints.jsonl`；
    4. 旧脚本将 `disconnect_baseline` 与 `disconnect_final_health` 混计入业务数（`local_passed_unique = 7`），`assertions = 0`、`stage_event_count = 0`、`ref_replayed_unique = 0`；
    5. 缺少 PG/MySQL 参考端真实重放、双向身份校验、持久化 `M` `connection_id`/错误计数追踪及冻结期限时间边界断言。
  - 补证改动：
    1. **Rust 侧（`pkg/server/pg_client_integration_test.rs`）**：为 `Pg20CoexistFixtureKind::Disconnect` 透传 `PG20_DISCONNECT_POLICY_VERSION` 与 `PG20_DISCONNECT_RECLAIM_DEADLINE_MS`（`5000`）；在 `record_rust_cp` 的 `lifecycle` 对象增补 `finished_worker_handles`/`pending_join_workers`/`spawned_workers`/`completed_workers`/`joined_workers`/`reaped_workers`；引入 18 号 `PgPauseWorkerReapGuard`（`service.pause_worker_reap_for_test()`）与 `wait_pg_disc_cleanup_window` / `wait_pg_disc_reclaimed` 闭包，实现全部 5 轮的回收阶段窗口观测、每轮资源增量与自主 worker reap 核验（`reaped_delta >= 1` 且绝不调用 `server.close()`），并落盘 32 条 `rust_checkpoints.jsonl` 快照。
    2. **Python 侧（`pkg/server/testdata/pg20_coexist_25_disconnect.py`）**：`disconnect_baseline` 归类 `setup`、`disconnect_final_health` 归类 `health`、5 轮断连归类 `business`；在全部 5 轮分别保留断开前对照、通过 18 号回收窗口检查点严格证明 `M` 期间读落在 `[cleanup_window_entered_ts_ms, cleanup_window_still_pending_ts_ms]` 且位于断开之后与 reap 释放之前；活动断连 3 轮在关闭 TCP 后**不提前手工释放屏障**，由真实 `!socket.is_peer_alive()` 唤醒并清理；补齐 `PersistentMysqlProbe`（`connection_id`、`error_count == 0`、`COM_QUERY` + `COM_STMT`、3 列完整 `ColumnDefinition41`）、双向身份验证、每轮 `A2`（Simple + Extended + Prepared）及 PG 18.4 / MySQL 8.0.46 真实参考重放。

## 2. 冻结输入与双入口拓扑

- **同实例双 listener**：同一 `Server` 实例通过 `start_client_server(domain, Some(0))` 暴露 PostgreSQL 与 MySQL 两个临时 TCP listener，共享 `CanonicalConnectionDomain` / `Domain`。
- **唯一夹具对象**（由 Rust 侧在首个 `CREATE` 前登记清理守卫，测试结束事务外 `DROP DATABASE` 并核查 `information_schema.schemata` 消失）：
  - 库 `D`（`db_d`，PG `public` schema 映射至 MySQL `D`）：
    - `t(id INT PRIMARY KEY, v INT)`，初态 `(1, 10)`
    - `t_null(id INT PRIMARY KEY, v INT, note VARCHAR(32))`，初态 `(1, 10, NULL)`
    - `bulk_cancel(id INT PRIMARY KEY, payload VARCHAR(128))`，60 行：`id = 1..=60`，`payload = format!("cancel_{id:04}_" + "c"*64)`
  - 哨兵库 `E`（`db_e`）：`t(id INT PRIMARY KEY, v INT)`，初态 `(1, 90)`。
- **冻结期限与策略**（由 `crate::pg_copy::PG_FROZEN_COPY_OUT_BUDGET_SPEC` 透传）：
  - `policy_version = "pg18-lifecycle-task36-v1"`
  - `resource_reclaim_deadline_ms = 5000`
- **双入口隔离约定**：
  - 全程**只关闭 PG 连接**，绝不触发服务端停服；
  - 持久化 MySQL 连接 `M`（`connection_id = 1` 不漂移、`error_count == 0`、`READ-COMMITTED`、`autocommit = 1`）贯穿全部 5 轮断连前、清理窗口期间和回收后，真实执行 `COM_QUERY` 与 `COM_STMT` 读取 `D.t_null` = `[["1", "10", None]]`（完整 3 列 `ColumnDefinition41`）、`D.t` = `[["1", "10"]]`、`E.t` = `[["1", "90"]]`；
  - 每轮回收归基线后新开独立 `libpq` 连接 `A2`（交替覆盖 `3.0` / `3.2`，第 5 轮覆盖 `3.0` 与 `3.2`，终态健康覆盖 `default` / `3.0` / `3.2`），先验初始 `I` 状态，再验证 Simple、Extended（`PQexecParams`）和 Prepared（`PQprepare` / `PQdescribePrepared` / `PQexecPrepared` / `DEALLOCATE`）读 `public.t` == `[["1", "10"]]`，关闭 `A2` 后再次核验归零再进入下一轮。

> **路径边界声明**：活动断连 3 轮消费 18 号 `COPY ... TO STDOUT` 屏障（`pkg/server/pg_copy.rs`）；非 COPY 普通 `SELECT` 活动断连屏障与全停服（`server.close()`）由上游 18 号单列验收，**不得将 COPY 路径结论外推至普通 SELECT**。

## 3. 5 轮断连场景、消费接口与 Checkpoint 契约

消费 18 号接口：
- `CopyOutBarrierPoint::ActiveReadBeforeFirstBatch`
- `CopyOutBarrierPoint::AfterRowEmitted { after_rows: 5 }`
- `CopyOutWriteBlockGuard(CopyOutWriteBlockMode::CleanBoundary)`
- `PgService::pause_worker_reap_for_test()`（`PgPauseWorkerReapGuard`）
- `PgService::lifecycle_resource_snapshot()`、`PgService::copy_out_accounting_snapshot()`、`copy_out_open_{table,query}_guards_for_test()`

5 轮业务场景（共 32 个 Rust <-> Python 精确检查点）：
1. **`disconnect_normal_terminate`**（`libpq` `3.0`，未提交 `v = 15`，正常 `PQfinish` / `X`）：
   - `arm_disc_normal_terminate` -> `PQfinish` -> `wait_disc_cleanup_window_normal_terminate`（断开生效且 `pending_join_workers == 1`）-> `M` 期间读 -> `confirm_disc_cleanup_still_pending_normal_terminate` -> `release_disc_normal_terminate`（自主 reap `reaped_delta == 1`，全资源归零）-> `M` 回收后读 + `A2(3.2)` -> `verify_disc_a2_closed_normal_terminate`。
2. **`disconnect_abnormal_eof`**（Raw PG Wire `3.0`，未提交 `v = 16`，不发 `X` 直接 TCP EOF）：
   - 同 1 的回收窗口观测与自主 reap 序列（`arm_disc_abnormal_eof` / `wait_disc_cleanup_window_abnormal_eof` / `confirm_disc_cleanup_still_pending_abnormal_eof` / `release_disc_abnormal_eof` / `verify_disc_a2_closed_abnormal_eof`，`A2(3.0)`）。
3. **`disconnect_active_materialize`**（Raw PG Wire `3.2`，未提交 `v = 17`，`ActiveReadBeforeFirstBatch`，客户端收到 `H` 与 `0` 行 `d`）：
   - `arm_disc_materialize` -> `wait_disc_materialize` -> `M` 屏障内断开前对照读 -> `confirm_disc_active_and_arm_reap_pause_materialize` -> 直接关 TCP（不提前释放屏障）-> 真实 `!socket.is_peer_alive()` 唤醒并清理 -> `wait_disc_cleanup_window_materialize` -> `M` 期间读 -> `confirm_disc_cleanup_still_pending_materialize` -> `release_disc_materialize` -> `M` 回收后读 + `A2(3.2)` -> `verify_disc_a2_closed_materialize`。
4. **`disconnect_active_after_row`**（Raw PG Wire `3.0`，未提交 `v = 18`，`AfterRowEmitted { after_rows: 5 }`，客户端收到 `H` + `5` 帧 `d`）：
   - 同 3 完整序列（`arm_disc_after_row` -> ... -> `verify_disc_a2_closed_after_row`，`A2(3.0)`）。
5. **`disconnect_active_blocked_send`**（Raw PG Wire `3.2`，未提交 `v = 19`，`CopyOutWriteBlockGuard(CleanBoundary)`，客户端收到 `H` 与 `0` 帧 `d`，服务端记账 `active_rows_emitted == 1`、`active_writing_frames == 1`、`active_writing_partial_frames == 0`、`active_in_flight_bytes > 0`）：
   - 同 3 完整序列（`arm_disc_blocked_send` -> ... -> `verify_disc_a2_closed_blocked_send`，`A2(3.0)` 与 `A2(3.2)`）。

## 4. 实测验证记录与证据索引

### 4.1 执行命令与槽位记录

- **执行命令**（仓库根目录，带隔离临时 PG 18.4 + MySQL 8.0.46 参考实例与 `PG_LIBPQ_LIBRARY=/opt/homebrew/opt/libpq/lib/libpq.5.dylib`）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_disconnect -- --exact --nocapture --test-threads=1
  ```
- **第 1 次完整验证**（补证后首次完整运行）：
  - 槽位：`slot-2`（`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-2`）
  - 退出码：`0`；测试数：`1 passed; 0 failed; 0 ignored`（耗时 `1.85s`）
  - 证据目录：`target/pg20-coexist-pg20_25_disconnect-95635_61194_1-1798649122332`
    - `summary.json` / `events.jsonl`（22 条）/ `rust_checkpoints.jsonl`（32 条）/ `cleanup_report.json`
- **第 2 次同输入重复验证**（验证新唯一证据目录与独立对象可重复性）：
  - 槽位：`slot-2`（`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-2`）
  - 退出码：`0`；测试数：`1 passed; 0 failed; 0 ignored`（耗时 `1.56s`）
  - 证据目录：`target/pg20-coexist-pg20_25_disconnect-95714_61227_1-1798649124659`
    - `summary.json` / `events.jsonl`（22 条）/ `rust_checkpoints.jsonl`（32 条）/ `cleanup_report.json`

### 4.2 场景统计与关键观测指标（来自第 1 次证据目录）

- **唯一场景计数**：
  - `raw_case_records = 7`、`unique = 7`、`duplicate_case_ids = []`（`setup = 1`, `business = 5`, `health = 1`）
  - `local_passed_unique = 5`（全部 5 轮业务断连场景）
  - `reference_replayed_unique = 5`（PG 18.4 与 MySQL 8.0.46 `replayed_cases` 均覆盖全部 5 项业务场景）
  - `non_target_pg_diff_and_cleanup_unique = 5`
  - `full_diff_and_cleanup_unique = 0`（因本机 PG 参考为 `180004` 非目标 `180006`，防伪报守卫如实置 0）
  - `stage_event_count = 15`、`assertion_count = 2171`、`cleanup_errors = []`、`failed = false`
- **5 轮业务场景实测明细**（`M` 全程 `connection_id = 1`、`73` 次查询、`0` 错误、`COM_PING` OK；每轮均满足 `inside_cleanup_window = true`、`cleanup_pending = 1`、`reaped_delta = 1`）：
  - `disconnect_normal_terminate`（`3.0`, `v=15`）：`detect = 14 ms`、`reclaim = 11 ms`（期限 `5000 ms`）、`M D.t_null (before/during/after) = 0.553 / 0.722 / 0.729 ms`、`A2(3.2)` 初始 `I` 且 Simple/Extended/Prepared 均为 `[["1", "10"]]`。
  - `disconnect_abnormal_eof`（`3.0`, `v=16`）：`detect = 11 ms`、`reclaim = 12 ms`、`M D.t_null = 0.516 / 0.659 / 0.693 ms`、`A2(3.0)` 初始 `I` 且读 `10`。
  - `disconnect_active_materialize`（`3.2`, `v=17`）：客户端收 `0` 行、`detect = 26 ms`、`reclaim = 26 ms`、`M D.t_null = 0.533 / 0.700 / 0.772 ms`、`peak_out = 0`、`peak_buf = 0`、`A2(3.2)` 初始 `I` 且读 `10`。
  - `disconnect_active_after_row`（`3.0`, `v=18`）：客户端收 `5` 行、`detect = 40 ms`、`reclaim = 11 ms`、`M D.t_null = 0.459 / 0.733 / 0.543 ms`、`peak_out = 395`、`peak_buf = 4678`、`A2(3.0)` 初始 `I` 且读 `10`。
  - `disconnect_active_blocked_send`（`3.2`, `v=19`）：客户端收 `0` 行（服务端 `active_rows_emitted = 1`、`active_writing_frames = 1`、`active_writing_partial_frames = 0`）、`detect = 26 ms`、`reclaim = 15 ms`、`M D.t_null = 0.524 / 0.688 / 0.515 ms`、`peak_out = 79`、`peak_buf = 4678`、`A2(3.0)` 与 `A2(3.2)` 均初始 `I` 且读 `10`。
- **参考端比对与差异记录**：
  - **PostgreSQL 18.4 (`180004`)**：在独立临时 schema 中真实重放 `normal_terminate`（`v=15` + `PQfinish`）、`abnormal_eof`（`v=16` + 底层 TCP `shutdown(SHUT_RDWR)` 不发 `X`）与 `active_copy`（`v=17` + 活跃 `COPY ... TO STDOUT` 中断 TCP），通过 `pg_stat_activity` 确认后端退出、观察者与新连接 `A2` 均读回 `[["1", "10"]]` 且 `A2` 的 `tx_status = I` 与核心列元数据（`name`/`oid`/`size`/`mod`/`format`）全部一致；临时 schema 已 `DROP CASCADE` 并经 `information_schema.schemata` 核验消失。
  - **MySQL 8.0.46**：在独立临时库中真实重放 `D.t_null`（`COM_QUERY` 与 `COM_STMT_EXECUTE` 返回 `[["1", "10", None]]`）、`D.t`（`10`）、`E.t`（`90`），值与列名/`type_code`/`decimals` 一致；如实记录 2 项协议元信息差异：`id.flags` 本地 `4099` vs MySQL 8.0.46 `20483`（MySQL 含 `PART_KEY_FLAG` `0x4000`），`note.charset` 本地 `46`（`utf8mb4_bin`）vs MySQL 8.0.46 `45`（`utf8mb4_0900_ai_ci`）；临时库已 `DROP DATABASE` 并核验消失。

## 5. 清理证据与已知缺口

- **清理验证**（`cleanup_report.json`）：
  - 停服前收敛耗时 `0 ms`（期限 `5000 ms`），`resource_counts = [0, 0, 0]`、`running_workers = 0`、`open_contexts = 0`、`active_executing_queries = 0`、`copy_out_active_sessions = 0`、`copy_out_active_buffered_bytes = 0`、`copy_out_active_output_bytes = 0`、`copy_out_open_table_guards = 0`、`copy_out_open_query_guards = 0`。
  - 登记的 2 个临时库 `db_d` / `db_e`（含 4 张表）均已删除并经 `information_schema.schemata` 核验消失。
  - 停服后 `post_close_resource_counts = [0, 0, 0]`、`pg_listener_closed = true`、`mysql_listener_closed = true`、`cleanup_errors = []`。
  - 脱敏核查：2 轮全部证据文件不含 `PG18_REFERENCE_DSN`、口令或 `cancel_key`；Cargo 槽位锁与 `/tmp/pg20_ref_t25.*` 临时目录均已清理。
- **已知缺口（交给大计划 21 汇总）**：
  1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：需在具备 PostgreSQL 18.6 精确参考实例的环境复跑以闭合 `full_diff_and_cleanup_unique`（当前 `0 / 5`，非目标 18.4 差分已闭合 `5 / 5`）。
  2. `ordinary_select_active_disconnect_barrier`：非 COPY 普通 `SELECT` 活动断连屏障与全停服验收由上游 18 号单列跟踪，不从 `COPY OUT` 外推。
  3. 当前使用默认测试存储 `CreateAnalyzeSession`；RealTiKV 场景按计划在范围外。
  4. 提交状态：未创建提交（`pkg/server/pg_client_integration_test.rs` 在本任务开始前已携带既有未提交脏改，`pkg/server/testdata/pg20_coexist_25_disconnect.py` 与 `docs/rust/pg20-coexist/25-disconnect.md` 在本任务开始前均为未跟踪文件，按 `plan.md` 与 `do-task-plans` 禁止误提交混脏或既有未跟踪整文件；待统一基线整理后提交）。
