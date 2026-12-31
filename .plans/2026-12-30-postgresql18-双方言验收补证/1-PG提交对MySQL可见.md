# 任务 1: PG提交对MySQL可见

先读并遵守[公共执行规则](plan.md)，按根 PLANS.md 维护本文件。

批次：【批次 1】 依赖：无

状态：待回归

## 目的与来源

大计划 20 的原任务 1，对应[当前场景说明](../../docs/rust/pg20-coexist/1-pg_commit.md)。PG连接A在唯一库D的public.t上BEGIN并把主键1的v由10改11，A读11，MySQL连接M新自动提交观察仍10；收到COMMIT完成后A/M均读11。分别覆盖Simple及参数化扩展写入，明确新Bind和观察事务边界。

## 文件和接口

- 已注册测试为 `pkg/server/pg_client_integration_test.rs` 中的 `pg_client_integration_test::pg20_coexist_pg_commit`。沿用现有模块和 `run_pg20_coexist_probe`。
- 测试脚本为 `pkg/server/testdata/pg20_coexist_01_pg_commit.py`，证据写回 `docs/rust/pg20-coexist/1-pg_commit.md`。本项独占脚本和说明。负责 `pkg/server/pg_client_integration_test.rs` 的 `run_pg20_coexist_probe` 公共部分和 `pkg/server/testdata/pg20_coexist_common.py` 的共用证据接线，向其余场景交接真实轨迹和缺证判定。
- SESSION-TXN。沿 `pkg/server/pg_session.rs` 的 `transaction_status`、`pkg/server/runtime.rs` 和 `pkg/session/runtime/transaction.rs` 查实际事务边界。相邻回归在 `pkg/server/pg_transaction_test.rs`，MySQL 侧在 `pkg/server/conn_test.rs`。

## 进度

- [x] (2026-12-30) 核对当前工作区、基线 SHA（`08f434412c6e638fb60914344f44df5da19aabab`）、本机参考工具（libpq 18.0、PostgreSQL 18.4、MySQL 8.0.46）和本项固定输入。
- [x] (2026-12-30) 修复打通 `astersql-session` 与 `astersql-server` 测试编译的既有未提交代码错误并记录首次基线运行；补齐 `run_pg20_coexist_probe`、`pg20_coexist_common.py`、`pg20_coexist_01_pg_commit.py` 与 `docs/rust/pg20-coexist/1-pg_commit.md` 的阶段事件、双端真实参考重放、缺证分类、防伪报校验与清理验证。
- [x] (2026-12-30) 同输入连续两次使用隔离临时 PG 18.4 + MySQL 8.0.46 参考实例复验通过（退出码 0、1088 条断言、0 清理错误），并核查提交范围（不可与开始前未跟踪/共享大改动分离，已保留工作区记录）。
- [ ] 待回归条件：提供 PostgreSQL 18.6（`server_version_num = 180006`）精确参考实例复跑以将 `full_diff_and_cleanup_unique` 从 0 闭合至 9，并在仓库层完成对既有未跟踪/未提交大改动的基线收敛或允许合入后再执行独立提交与删卡。

## 发现

- 2026-12-30 静态核对：`main` 只打开参考连接，未按相同事务轨迹取证；`run_pg20_coexist_probe` 先建库再安装清理守卫，`summary` 的通过条件没有要求区分参考探测与真实重放，且 `record_case` 提前去重会掩盖重复记录。
- 2026-12-30 既有编译问题（单列准备问题）：首次在 slot-1 编译 `astersql-server --lib` 遇到工作区既有未提交代码编译失败：
  - `pkg/session/runtime/dml.rs:6582`：`bytea_text_input` 返回 `PgByteaError` 元组结构体，原代码按二元组 `(state, msg)` 解构导致 E0308；修正为 `|e| super::pg_schema::namespace_error(e.0, e.1)`。
  - `pkg/server/pg_extended.rs:1945`：`Extended` 实现 `Drop` 后在 `Extended::new` 中用 `..Self::default()` 触发 9 处 E0509；改为先构造 `Self::default()` 再赋 `startup_epoch_micros`。
  - `pkg/server/pg_conn.rs:2217`：`workers.shrink_to(workers.len().max(16))` 触发 E0502；提取 `target_cap`。
  - `pkg/server/pg_copy.rs:8651,8865,9711,10282`：`CopyOutSocket::enter` 失败分支在匹配临时值存活期重复可变借用 `socket`（3 处 E0499）；将 `socket.mark_framing_broken()` 移入 `CopyOutSocket::enter` 的错误返回前。
  - `pkg/server/pg_conn_test.rs`（1 处）、`pkg/server/pg_transaction_test.rs`（3 处）、`pkg/server/pg_dml_test.rs`（12 处）：`DualServerGuard` 仍声明 `crate::server::Server` 而非 `Arc<crate::server::Server>`；`pkg/server/pg_types_test.rs:1500` 的 `Copy14ServiceGuard` 仍声明 `Option<PgService>` 而非 `Option<Arc<PgService>>`；3 处 `(frames, frames.len() as u64)` 触发 E0382 改为先取 `count`；`pkg/server/pg_dml_test.rs:17935,18011` 的 `pg10_rows` 返回 `Vec<Vec<u8>>`，将期望值对齐为 `text_row(...)`。
- 2026-12-30 运行期实测发现：
  - 沙盒内本地 TCP `127.0.0.1` 连接被阻止（`PermissionError: [Errno 1] Operation not permitted`），编译留在沙盒内执行，实机运行与临时参考库启停需使用 `BypassSandbox`。
  - 真实 PostgreSQL 18.4 对 `SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED` 会发 `WARNING: SET TRANSACTION can only be used in transaction blocks`，参考端改用标准 PG 语法 `SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED` 后零告警。
  - 真实 MySQL 8.0.46 默认对 `root@localhost` 下发 `AuthSwitchRequest (0xFE)`（`caching_sha2_password`）及 `0x01 0x03` fast-auth-ok，`MysqlWireClient._handshake` 补齐握手处理后顺利连通并完成完整协议重放。
  - 差分结果：MySQL 8.0.46 的 `COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE` 列定义（`name`/`type_code`/`charset`/`decimals`/`length`/`flags`）与值完全一致（`metadata_deltas = {}`）；PostgreSQL 18.4 的命令标签、影响行数、事务状态转换与 `oid=23/size=4/mod=-1/attribute=2` 完全一致，仅实例分配的 `table` OID 不同（local `1073742146` vs ref `16384`）。

## 决策

- 2026-12-30 规划时决定复用原测试入口，先从 PG 提交场景固定公共观测方式，避免每个脚本各自定义有效数。
- 2026-12-30 决定使用本机隔离临时目录启停 PostgreSQL 18.4 与 MySQL 8.0.46 参考实例做真实双端重放，并在 `CoexistHarness` 与 `run_pg20_coexist_probe` 强制执行防伪报守卫：仅当 PG 为 `180006`（`exact_replayed`）、MySQL 为 `replayed` 且 `cleanup_errors` 为空时 `full_diff_and_cleanup_unique` 才可大于 0；PG `180004` 单列为 `non_target_version_replayed`，保留 `exact_pg18_6_reference` 缺口。
- 2026-12-30 核对 Git 状态后决定不创建提交并保持本任务为 `待回归`：原因一是本项修改的 4 个目标文件（`pkg/server/pg_client_integration_test.rs` 及 3 个未跟踪文件 `pg20_coexist_common.py`、`pg20_coexist_01_pg_commit.py`、`1-pg_commit.md`）和 8 个既有编译修复文件全部属于开始前已存在的未跟踪文件或数万行未提交改动内部，按 `plan.md`「不可将开始前的未跟踪脚本或共用文件整份误提交，无法分离时保留记录」无法安全分离提交；原因二是本机缺少 PG 18.6（`180006`）参考构建导致 `full_diff_and_cleanup_unique = 0`。所有批次 1 公共接口与编译修复均已就位并验证通过，不阻塞批次 2 并行推进。

## 实施与恢复

1. 已完成 `pkg/server/pg_client_integration_test.rs::run_pg20_coexist_probe` 公共升级：首个 `CREATE DATABASE` 前登记清理守卫与对象表、强制拒绝复用非空证据目录、传入 `PG20_TASK_ID`/`PG20_GIT_SHA`/`PG20_GIT_DIRTY`/`PG20_STORAGE_MODE`、持久化 `cleanup_report.json`（含停服前资源归零期限/实测、停服后 `[0,0,0]`、双监听关闭及 `information_schema.schemata` 确认库消失）、校验 `duplicate_case_ids == []` 与防伪报 `full_diff_and_cleanup_unique` 守卫。
2. 已完成 `pkg/server/testdata/pg20_coexist_common.py` 共用接线（向后兼容 2–25 号脚本）：补齐 MySQL 8.0 `AuthSwitchRequest`/`0x01 0x03` 握手、输出 `pg_field_meta`/`mysql_col_meta`/`redact_text`、新增 `check`、`record_stage`、`mark_cleanup_verified`、`capture_pg_session_context`、`capture_mysql_session_context`、`pg_read_ordered_rows`、`mysql_read_ordered_rows`、`open_pg_reference_extra`、`open_mysql_reference_extra`、`mark_pg_reference_replayed`、`mark_mysql_reference_replayed`，以及原始重复追踪与独立业务/本地/参考/完整差分计数。
3. 已完成 `pkg/server/testdata/pg20_coexist_01_pg_commit.py`：对齐 `task_id = "pg20_01_pg_commit"`，实现 PG 18.4 双连接与 MySQL 8.0.46 真实参考重放及专用对象清理核验、3 路径 × 3 协议模式共 9 项业务场景的 5 阶段有序行取证、重置前独立观察连接核验与逐项差分记录。
4. 已完成 `docs/rust/pg20-coexist/1-pg_commit.md` 实测证据回填，并对 `pkg/server/pg_client_integration_test.rs` 执行 `rustfmt --edition 2024 --config skip_children=true`。

## 验证与接受条件

从仓库根目录领取下述槽位后使用默认 features。首次观测、补断言后及局部修复后使用同一过滤器：

    env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_pg_commit -- --exact --nocapture --test-threads=1

验收结果：

- 槽位：`slot-1`；绝对路径 `CARGO_TARGET_DIR`：`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`（锁已释放）
- 退出码：`0`（首次完整双端参考运行与同输入重复复验两次均退出码 `0`）
- Rust 测试数：`1 passed; 0 failed; 0 ignored; 1366 filtered out`（`1.54s`）
- 有效数：`passed/unique/raw_case_records = 12/12/12`（`duplicate_case_ids = []`），`business_unique = 9`，`local_passed_unique = 9`，`reference_replayed_unique = 9`（PG 18.4 + MySQL 8.0.46），`non_target_pg_diff_and_cleanup_unique = 9`，`full_diff_and_cleanup_unique = 0`，`stage_event_count = 41`，`assertion_count = 1088`，`cleanup_errors = []`
- 资源与清理基线：停服前 `drain_deadline_ms = 5000` / `drain_elapsed_ms = 0` / `resource_counts = [0, 0, 1]` / `copy_out_active_sessions = 0` / `table_guards = 0` / `query_guards = 0`；停服后 `post_close_resource_counts = [0, 0, 0]`，`pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 均已删除且经 `information_schema.schemata` 验证消失。
- 脱敏证据目录：
  - 首次完整双端参考：`target/pg20-coexist-pg20_01_pg_commit-68647_55990_1-1798645010704`
  - 重复复验：`target/pg20-coexist-pg20_01_pg_commit-68946_56073_1-1798645070980`

## 结果与回顾

- 所有批次 1 公共代码接线（`run_pg20_coexist_probe`、`pg20_coexist_common.py`、工作区既有编译错误修复）、任务 1 脚本和说明文档均已落地并通过连续两次带 PG 18.4 / MySQL 8.0.46 真实参考重放的实机验证，批次 2 可直接复用这些公共接口并行推进。
- 保留 `待回归` 与本任务文件，不误提交既有未跟踪/共享大改动：待提供 PG `180006` 参考构建复跑闭合 `full_diff_and_cleanup_unique = 9`，并在仓库统一收敛既有未提交基线后完成最终提交与删卡。

## Cargo 共享槽位规则

1. 同一仓库的所有计划和任务共用仓库根目录下的 `target/rust-slot-1` 至 `target/rust-slot-10`，不得为任务、会话或计划另建构建目录，也不得按任务编号取模固定分配。
2. 每次构建/验证阶段开始前，创建仓库根目录下的 `target/rust-slot-locks`；依次用原子命令 `mkdir target/rust-slot-locks/slot-N.lock` 尝试领取槽位，`N` 为 1–10。仅 `mkdir` 成功者获得该槽位；这些相对路径命令从仓库根目录执行。
3. 领取成功后，在自己的锁目录中记录计划、任务、会话标识和持有进程 PID。同一槽位同时只允许一个持有者；已占用时尝试下一个，仅全部 10 个槽位都占用时等待并重试。
4. 将 `CARGO_TARGET_DIR` 设置为领取槽位的绝对路径，例如领取槽位 3 后，从仓库根目录执行 `export CARGO_TARGET_DIR="$PWD/target/rust-slot-3"`。示例编号不代表固定分配。
5. 所有 Cargo 构建、检查、测试以及调用 Cargo 的脚本和子进程均继承该设置，不得通过 `--target-dir` 或其他配置绕过槽位；生成的二进制也从该槽位定位。
6. 该阶段的 Cargo、脚本以及使用槽位产物的子进程全部结束后，删除自己写入的占用记录，并用 `rmdir` 释放自己的锁目录；保留槽位编译缓存供后续任务复用。
7. 正常结束、失败和中断均须清理自己的锁；在后台进程或其他使用槽位产物的进程仍运行时不得提前释放。规划清理步骤时覆盖这三种退出路径。
8. 遗留锁须先核实持有会话及相关进程已结束；无法确认则保持占用，不得删除其他活跃任务的锁、进程或缓存。
9. 生成或更新计划时，统一移除与这些规则冲突的单一 Rust 共享构建空间、逐任务独立目录和 Cargo 缓存全局独占窗口要求；仍须遵守源码文件占用、真实业务依赖和其他共享验证资源的互斥，不能仅因缓存分槽就把任务判定为可并行。
10. 最终验证记录包含实际槽位、绝对路径 `CARGO_TARGET_DIR`、确切命令、退出码和有效测试数量；按现行根 AGENTS.md，Rust 修改后仅对本项修改的文件运行 `rustfmt --edition 2024 --config skip_children=true`（命令末尾逐个追加修改文件路径），再运行相应验证。编译成功或零测试不能替代行为验收证据。
