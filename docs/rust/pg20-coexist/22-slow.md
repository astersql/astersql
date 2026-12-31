# Task 22: 慢读期间另一入口服务 (`22-slow`)

> **验证状态：本地与 PG 18.4 + MySQL 8.0.46 参考重放通过（待 PG 18.6 精确参考回归与统一基线提交）**

## 1. 任务范围与实测基线信息

- **来源任务**：`.plans/2026-12-30-postgresql18-双方言验收补证/22-慢读期间另一入口服务.md`（承接大计划 20；消费 18 号既有冻结预算与真实发送阻塞/暂停屏障，验证慢读暂停与真实 OS TCP 发送背压期间同进程 MySQL 入口持续正常服务及资源归基线）。
- **测试入口**：
  - Rust 集成测试：`pkg/server/pg_client_integration_test.rs::pg20_coexist_slow`（经 `run_pg20_coexist_probe`）
  - Python 双入口脚本：`pkg/server/testdata/pg20_coexist_22_slow.py`
  - 共享夹具库：`pkg/server/testdata/pg20_coexist_common.py`（复用 `pg16_libpq_common.py` 的真实 `libpq` 与 `RawPgWire`，以及真实 `MysqlWireClient`）
- **基线与存储模式**：
  - Git HEAD SHA：`08f434412c6e638fb60914344f44df5da19aabab`（工作区 `dirty`，含未提交补证与上游既有改动）
  - 存储模式：`CreateAnalyzeSession`（非 RealTiKV，RealTiKV 在范围外）
  - 真实 `libpq`：`180000`（`/opt/homebrew/opt/libpq/lib/libpq.5.dylib`）
  - 参考端：
    - PostgreSQL 18.4（`server_version_num = 180004`，非目标 `180006`，隔离临时实例，已真实重放并验证清理）
    - MySQL `8.0.46`（隔离临时实例，已真实重放并验证清理）

## 2. 冻结输入与双入口拓扑

- **同实例双 listener**：同一 `Server` 实例通过 `start_client_server(domain, Some(0))` 暴露 PostgreSQL 与 MySQL 两个临时 TCP listener，共享 `CanonicalConnectionDomain` / `Domain`。
- **唯一夹具对象**（由 Rust 侧预创建，清理守卫在首个 `CREATE` 前登记，每轮结束事务外 `DROP DATABASE` 并核查 `information_schema.schemata` 消失）：
  - 库 `D`（`db_d`，PG `public` schema 映射至 MySQL `D`）：
    - `t(id INT PRIMARY KEY, v INT)`，初态 `(1, 10)`
    - `t_null(id INT PRIMARY KEY, v INT, note VARCHAR(32))`，初态 `(1, 10, NULL)`
    - `bulk_slow(id INT PRIMARY KEY, payload VARCHAR(512))`，320 行：`id = 1..=320`，`payload = format!("row_{id:04}_" + "x"*200)`（SHA-256 `6a665a81eb53c758350c321019e2c544425811672529e74aa427945dd32c2208`）
    - `bulk_slow_os(id INT PRIMARY KEY, payload TEXT)`，96 行 x 32 KiB（约 3 MiB，与 18 号 `pg_lifecycle_36` 规模对齐，`id = 1..=96`，每行确定性唯一内容，SHA-256 `718c04337fafdab717f26de23fc3f9f6ef8637cfc155e6abdd8165887cdc3c4f`）
  - 哨兵库 `E`（`db_e`）：
    - `t(id INT PRIMARY KEY, v INT)`，初态 `(1, 90)`
- **消费的 18 号冻结参数**（由 Rust 直接从 `crate::pg_copy::PG_FROZEN_COPY_OUT_BUDGET_SPEC` 透传至 Python 环境变量）：
  - `policy_version = "pg18-lifecycle-task36-v1"`
  - `slow_read_rate_bytes_per_sec = 524288`（512 KiB/s）
  - `pause_resume_hold_ms = 250`
  - `blocked_send_observation_threshold_ms = 50`
  - `resource_reclaim_deadline_ms = 5000`
  - `max_buffered_bytes = 8388608`（8 MiB）
  - `max_concurrent_copy_out = 16`
  - `max_write_stall_duration_ms = 10000`
  - `max_total_duration_ms = 300000`
  - `tuned_socket_buf_bytes = 16384`（服务端 `SO_SNDBUF = 16 KiB`，客户端 `connect()` 前设置 `SO_RCVBUF = 16 KiB`）
- **会话隔离级别与协议路径**：
  - PG：`READ COMMITTED`；覆盖 `libpq` `default` / `3.0` / `3.2`（Simple、`PQexecParams`、`PQprepare`/`PQdescribePrepared`/`PQexecPrepared`）以及 Raw PG Wire `3.0` / `3.2` 的 `COPY ... TO STDOUT`。
  - MySQL：保持**同一条持久化连接 `M`** 贯穿全流程（全程校验 `connection_id` 不漂移、`error_count == 0`），`READ-COMMITTED` + `autocommit = 1`，覆盖 `COM_QUERY` 与 `COM_STMT_PREPARE`/`COM_STMT_EXECUTE`/`COM_STMT_CLOSE`。

## 3. 屏障、真实发送阻塞与 Checkpoint 契约

本任务严格区分**确定性暂停屏障**与**真实 OS 发送阻塞背压**，严禁凭人工暂停宣称真实背压：

1. **确定性暂停/恢复屏障**（`slow_paused_resume_{3.0,3.2}`，`proves_real_os_backpressure = false`）：
   - `arm_slow_barrier_{label}`：安装 `CopyOutBudget { max_batch_rows: 16, ..default() }` 与 `CopyOutBarrierPoint::AfterRowEmitted { after_rows: 20 }`（目标 `bulk_slow`）。
   - `slow_paused_{label}`：确认精确发出 20 行后命中屏障且 `active_sessions >= 1`、`active_executing_queries >= 1`。
   - `slow_still_paused_{label}`：在 `M` 完成 3 次 `COM_QUERY` + 1 次 `COM_STMT_EXECUTE`（`D.t_null`）及 `D.t`/`E.t` 读取之后、释放屏障之前核验 `active_rows_emitted == 20` 且屏障仍持有，证明 `M` 在暂停窗口内完成而非释放后才读完。
   - `release_slow_barrier_{label}` -> 释放屏障并排空剩余 300 行。
   - `slow_barrier_drained_{label}` -> 核验 COPY OUT 账目归零、`peak_buffered_bytes <= max_buffered_bytes`，随后恢复默认预算。
2. **真实 OS 内核 TCP 发送缓冲阻塞慢读**（`slow_os_backpressure_{3.0,3.2}`，`proves_real_os_backpressure = true`，**无任何人工暂停钩子**）：
   - `arm_os_slow_{label}`：断言无合成屏障，通过 `SocketSndbufGuard` 设置 `service.set_socket_sndbuf_for_test(Some(16384))` 并重置峰值计数；客户端连接前设置 `SO_RCVBUF = 16384`。
   - `confirm_os_slow_blocked_{label}`：客户端读完 `H` 和前 3 行 `d` 后停止读 socket，Rust 轮询确认真实 OS 阻塞发送（`active_executing_queries >= 1`、`active_sessions >= 1`、`active_writing_frames >= 1`、`write_backpressure_events >= 1`、`current_write_stall_nanos >= 50ms`、`active_buffered_bytes <= max_buffered_bytes`）。
   - 阻塞窗口内，持久化 `M` 完成 3 次 `COM_QUERY` + 1 次 `COM_STMT_EXECUTE` 读 `D.t_null` 以及 `D.t`/`E.t` 读取，并持续保持至少 `250ms`（`PAUSE_HOLD_MS`）。
   - `verify_os_slow_still_blocked_{label}`：在 PG 恢复读取之前，Rust 立即核验 PG 仍处于活跃写阻塞（`active_writing_frames >= 1`、`write_backpressure_events >= 1`）并确认单帧连续阻塞达 `>= 200ms`，证明 `M` 在真实背压窗口内完成。
   - 客户端按冻结速率 `512 KiB/s` 节拍读完剩余 93 行 + `c` + `C(COPY 96)` + `Z(I)`，逐行校验主键顺序、完整 payload 与 SHA-256，并在同一 PG 连接及同一 `M` 上做恢复读。
   - `verify_os_slow_reclaimed_{label}`：恢复 `SO_SNDBUF`，在 `5000ms` 期限内确认 PG 活动会话/socket/worker/context/查询、COPY OUT 账目与 table/query guards 全部归零，且核验 `write_backpressure_events >= 1`、`peak_write_stall_nanos >= 200ms`、`peak_output_bytes > 3 MiB`、`peak_buffered_bytes <= max_buffered_bytes`。

> **路径边界声明**：本任务仅验证 `COPY ... TO STDOUT` 慢读暂停与真实 OS 发送背压路径；普通 `SELECT` 的慢读流控/背压由上游 18 号单独跟踪，**不得将 COPY 路径结论外推至普通 SELECT**。

## 4. 实测验证记录与证据索引

### 4.1 执行命令与槽位记录

- **执行命令**（仓库根目录，带隔离临时 PG 18.4 + MySQL 8.0.46 参考实例与 `PG_LIBPQ_LIBRARY=/opt/homebrew/opt/libpq/lib/libpq.5.dylib`）：
  ```bash
  env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_slow -- --exact --nocapture --test-threads=1
  ```
- **第 1 次完整验证**（修改后首次全量复验）：
  - 槽位：`slot-1`（`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`）
  - 退出码：`0`；测试数：`1 passed; 0 failed; 0 ignored`（耗时 `13.89s`）
  - 证据目录：`target/pg20-coexist-pg20_22_slow-72545_58263_1-1798646895594`
    - `summary.json` / `events.jsonl` / `rust_checkpoints.jsonl` / `cleanup_report.json`
- **第 2 次同输入重复验证**（验证唯一证据目录与独立对象可重复性）：
  - 槽位：`slot-2`（`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-2`）
  - 退出码：`0`；测试数：`1 passed; 0 failed; 0 ignored`（耗时 `14.09s`）
  - 证据目录：`target/pg20-coexist-pg20_22_slow-73553_58427_1-1798646992763`

### 4.2 场景统计与关键观测指标（来自第 1 次证据目录）

- **唯一场景计数**：
  - `raw_case_records = 8`、`unique = 8`、`duplicate_case_ids = []`（`setup = 1`, `business = 6`, `health = 1`）
  - `local_passed_unique = 6`（仅计 6 个业务场景：`slow_normal_control_{3.0,3.2}`、`slow_paused_resume_{3.0,3.2}`、`slow_os_backpressure_{3.0,3.2}`）
  - `ref_replayed_unique = 6`（PG 18.4 + MySQL 8.0.46 双端真实重放）
  - `non_target_pg_diff_and_cleanup_unique = 6`
  - `full_diff_and_cleanup_unique = 0`（因本机 PG 参考为 `180004` 非目标 `180006`，防伪报守卫如实置 0）
  - `stage_event_count = 20`、`assertion_count = 11231`、`cleanup_errors = []`、`failed = false`
- **确定性暂停/恢复观测（320 行、16 行批次、第 20 行屏障）**：
  - `3.0`：暂停期间 `M` 三次普通读耗时 `0.434 / 0.428 / 0.418 ms`，准备读 `0.604 ms`，均在 `slow_still_paused_3.0`（`active_rows_emitted = 20`）前完成；恢复后 320 行完整 SHA-256 与 PG 18.4 一致。
  - `3.2`：暂停期间 `M` 三次普通读耗时 `0.462 / 0.449 / 0.434 ms`，准备读 `0.713 ms`，均在 `slow_still_paused_3.2` 前完成；恢复后 320 行完整 SHA-256 与 PG 18.4 一致。
- **真实 OS 发送阻塞背压观测（96 x 32 KiB ~3 MiB、无合成暂停、512 KiB/s 节拍恢复）**：
  - `3.0`：确认阻塞（`write_backpressure_events = 1 -> 11 -> 208`，持续阻塞 `218 ms`，峰值写阻塞 `604 ms`，`peak_buffered_bytes = 2,097,278 <= 8 MiB`，`peak_output_bytes = 3,146,103 > 3 MiB`）；阻塞窗口内 `M` 三次普通读 `1.033 / 0.690 / 0.630 ms`、准备读 `0.832 ms`，全部在 `verify_os_slow_still_blocked_3.0` 前完成；恢复有效读取速率 `523,399.3 B/s`（目标 `524,288 B/s`），96 行 SHA-256 与 PG 18.4 逐字节一致；关闭后 **17 ms** 内全部资源归零（期限 `5000 ms`）。
  - `3.2`：确认阻塞（`write_backpressure_events = 1 -> 14 -> 216`，持续阻塞 `212 ms`，峰值写阻塞 `596 ms`，`peak_buffered_bytes = 2,097,278 <= 8 MiB`，`peak_output_bytes = 3,146,103 > 3 MiB`）；阻塞窗口内 `M` 三次普通读 `0.880 / 0.589 / 0.611 ms`、准备读 `0.749 ms`，全部在 `verify_os_slow_still_blocked_3.2` 前完成；恢复有效读取速率 `523,382.3 B/s`，96 行 SHA-256 与 PG 18.4 逐字节一致；关闭后 **22 ms** 内全部资源归零（期限 `5000 ms`）。
- **参考端比对与差异记录**：
  - **PostgreSQL 18.4 (`180004`)**：`t`（Simple / Extended 值与 `name`/`oid`/`size`/`mod`/`format`）、`COPY bulk_slow TO STDOUT`（`COPY 320` 与 SHA-256）、`COPY bulk_slow_os TO STDOUT`（`COPY 96` 与 SHA-256）全部完全一致；临时 schema 已 `DROP CASCADE` 并确认从 `information_schema.schemata` 消失。
  - **MySQL 8.0.46**：`D.t_null`（`COM_QUERY` 与 `COM_STMT_EXECUTE` 返回 `[["1", "10", None]]`）、`D.t`（`10`）、`E.t`（`90`）值与列名/`type_code`/`decimals` 一致；如实记录两项协议元信息差异：`id.flags` 本地 `4099` vs MySQL 8.0.46 `20483`（MySQL 带 `PART_KEY_FLAG` `0x4000`），`note.charset` 本地 `46`（`utf8mb4_bin`）vs MySQL 8.0.46 `45`（`utf8mb4_0900_ai_ci`）；临时库已 `DROP DATABASE` 并确认消失。

## 5. 清理证据与已知缺口

- **清理验证**（`cleanup_report.json`）：
  - 停服前收敛耗时 `0 ms`（期限 `5000 ms`），`resource_counts = [0, 0, 0]`、`running_workers = 0`、`open_contexts = 0`、`active_executing_queries = 0`、`copy_out_active_sessions = 0`、`copy_out_active_buffered_bytes = 0`、`copy_out_active_output_bytes = 0`、`copy_out_open_table_guards = 0`、`copy_out_open_query_guards = 0`。
  - 登记的 2 个临时库 `db_d` / `db_e`（含 5 张表）均已删除并经 `information_schema.schemata` 核验消失。
  - 停服后 `post_close_resource_counts = [0, 0, 0]`、`pg_listener_closed = true`、`mysql_listener_closed = true`、`cleanup_errors = []`。
  - 脱敏核查：全部证据文件不含 `PG18_REFERENCE_DSN`、口令或 `cancel_key`。
- **已知缺口（交给大计划 21 汇总）**：
  1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：需在具备 PostgreSQL 18.6 精确参考实例的环境复跑以闭合 `full_diff_and_cleanup_unique`（当前 `0 / 6`，非目标 18.4 差分已闭合 `6 / 6`）。
  2. `ordinary_select_slow_read_backpressure`：普通 `SELECT` 慢读背压由上游 18 号跟踪，不从 COPY OUT 外推。
  3. 当前使用默认测试存储 `CreateAnalyzeSession`；RealTiKV 场景按计划在范围外。
