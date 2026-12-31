# 任务 5: PG失败事务不污染MySQL

先读并遵守[公共执行规则](plan.md)，按根 PLANS.md 维护本文件。

批次：【批次 2】 依赖：批次 1 的任务 1

状态：待回归

## 目的与来源

大计划 20 的原任务 5，对应[当前场景说明](../../docs/rust/pg20-coexist/5-pg_failed.md)。A BEGIN 写 13 后重复插入主键 1，核 23505、E、后续 SELECT 为 25P02，扩展 Sync 后仍 E；每阶段 M 真实读 10 并成功执行合法会话设置。A ROLLBACK 回 I 后两端读 10，原 A 合法查询成功。

## 文件和接口

- 已注册测试为 `pkg/server/pg_client_integration_test.rs` 中的 `pg_client_integration_test::pg20_coexist_pg_failed`。沿用现有模块和 `run_pg20_coexist_probe`。
- 测试脚本为 `pkg/server/testdata/pg20_coexist_05_pg_failed.py`，证据写回 `docs/rust/pg20-coexist/5-pg_failed.md`。本项独占脚本和说明。
- SESSION-TXN-FAILED。沿 `pkg/server/pg_session.rs` 的 `transaction_status`、`pkg/server/runtime.rs` 和 `pkg/session/runtime/transaction.rs` 查实际事务边界。相邻回归在 `pkg/server/pg_transaction_test.rs`，MySQL 侧在 `pkg/server/conn_test.rs`。本项未改动任何 Rust 生产或共享文件。

## 进度

- [x] (2026-12-30) 核对当前工作区、基线 SHA（`08f434412c6e638fb60914344f44df5da19aabab`）、本机参考环境（libpq 18.0、PostgreSQL 18.4、MySQL 8.0.46）和本项固定输入。
- [x] (2026-12-30) 记录首次基线运行，补齐 `pkg/server/testdata/pg20_coexist_05_pg_failed.py` 的全部断言（`h.check`）、`task_id` 对齐、Wire Describe 3.0/3.2 探测、每阶段有序行与首错 `23505` 不被 `25P02` 覆盖核验、连续独立 `Sync` 保 `E`、MySQL `COM_QUERY` + `COM_STMT_PREPARE/EXECUTE` 与四阶段时区轮换防串扰、重置前独立观察连接核验，以及 PG 18.4 双连接与 MySQL 8.0.46 双连接真实参考重放。
- [x] (2026-12-30) 同输入连续两次使用隔离临时 PG 18.4 + MySQL 8.0.46 参考实例复验通过（退出码 0、1714 条断言、0 清理错误），回填 `docs/rust/pg20-coexist/5-pg_failed.md`，并核查提交范围（两目标文件为开始前已存在的未跟踪文件，不整份误提交，保留工作区记录）。
- [ ] 待回归条件：提供 PostgreSQL 18.6（`server_version_num = 180006`）精确参考实例复跑以将 `full_diff_and_cleanup_unique` 从 0 闭合至 5，并在仓库层收敛既有未跟踪脚本与文档基线后完成最终提交与删卡。

## 发现

- 2026-12-30 静态与首次基线观测（`slot-1`，证据目录 `target/pg20-coexist-pg20_05_pg_failed-69603_57866_1-1798646597064`）：
  - 原脚本 `task_id` 为 `"pg20_coexist_05_pg_failed"`，与 Rust `task_id = "pg20_05_pg_failed"` 不一致；使用裸 `assert` 导致 `assertion_count = 0`；未写阶段事件（`stage_event_count = 0`）；将 `pg_failed_independent_verify` 误归入 `business` 导致 `local_passed_unique = 6`；参考连接仅打开未做真实失败事务与时区轮换重放（`ref_replayed_unique = 0`）；缺少 MySQL `COM_STMT_PREPARE/EXECUTE`、PG 时区防串扰核验、首错不被 `25P02` 覆盖核验及重置前独立连接核验。
  - 沙盒内本地 TCP `127.0.0.1` 连接被拦截（`Operation not permitted`），实机运行与临时参考库启停需使用 `BypassSandbox`。
- 2026-12-30 补断言与双参考复验发现（`slot-1`，Run 1 与 Run 2 连续两次均通过）：
  - AsterSQL 跨方言失败事务隔离、扩展 `Sync` 保持 `E`、首错 `23505` 与后续 `25P02` 诊断以及 MySQL 侧读取与时区会话独立性均正常，无生产 bug 需改 Rust 代码。
  - 差分结果：PostgreSQL 18.4（`server_version_num = 180004`）双连接重放的 `BEGIN` → `UPDATE v=13`（`UPDATE 1`、`0000000d`）→ 重复主键 `23505`/`E` → Simple 与 Extended 文本/二进制 `25P02`/`E` → `ROLLBACK`/`I` → 恢复读 `10`/`0000000a` 在命令标签、SQLSTATE 链、`tx_status` 与列元数据（`name="v"`、`oid=23`、`size=4`、`mod=-1`、`format=0`、`attribute=2`）均完全一致，仅实例分配的 `table` OID 不同（local `1073742146` vs ref `16384`/`16390`）。
  - MySQL 8.0.46 双连接重放的 `COM_QUERY`/`COM_STMT_PREPARE/EXECUTE` 读取与四阶段 `SET SESSION time_zone` 轮换及 `ColumnDefinition41` 元数据（`name`/`type_code`/`charset`/`decimals`/`length`/`flags`/`warnings=0`）与本地完全一致（`com_query_metadata_deltas = {}`，`com_stmt_metadata_deltas = {}`）。
  - 已核查两次运行的 `events.jsonl`、`summary.json`、`cleanup_report.json` 无敏感凭证/DSN 泄露，临时目录 `/tmp/pg20_ref_t05.*` 与槽位锁 `slot-1.lock` 均已清除。

## 决策

- 2026-12-30 规划时决定复用原测试入口，复用第 1 项交接的证据格式与清理，独立重放本项输入。
- 2026-12-30 决定保留全部已有变体名称（`pg_failed_libpq_{default,3.0,3.2}`、`pg_failed_raw_extended_sync_{3.0,3.2}`、`pg_failed_independent_verify`），将 `pg_failed_independent_verify` 归类为 `category="cleanup"`，补充 `pg_failed_wire_describe_{3.0,3.2}`（`category="probe"`），并补齐首错冻结校验、连续独立 `Sync` 保 `E`、MySQL `COM_STMT` 与 PG 时区防串扰核验及重置前独立观察连接核验。
- 2026-12-30 核对 Git 状态后决定不创建提交并保持本任务为 `待回归`：原因一是本项独占修改的两个文件（`pkg/server/testdata/pg20_coexist_05_pg_failed.py` 与 `docs/rust/pg20-coexist/5-pg_failed.md`）均属于开始前已存在的未跟踪文件（`??`），按 `plan.md`「不可将开始前的未跟踪脚本或共用文件整份误提交，无法分离时保留记录」不能整份提交；原因二是本机缺少 PostgreSQL 18.6（`180006`）精确参考构建导致 `full_diff_and_cleanup_unique = 0`。本项本地、双端参考（PG 18.4 + MySQL 8.0.46）与清理证据均已闭合，不阻塞后续批次。

## 实施与恢复

1. 已升级 `pkg/server/testdata/pg20_coexist_05_pg_failed.py`：
   - 对齐 `task_id = "pg20_05_pg_failed"`、`CAPABILITY = "SESSION-TXN-FAILED.pg_failed_to_mysql"`，全部断言切至 `h.check(...)`。
   - 新增 `_verify_mapping_and_identity`（记录完整会话身份、隔离级别、`search_path`、`sql_mode`、`information_schema.tables` 及 `D.t`/`E.t` 有序初态）与 `_collect_wire_describe_evidence`（3.0 / 3.2 `category="probe"`）。
   - 新增 `_replay_pg_reference`（PG 双连接重放 `23505 -> E -> Simple/Extended 25P02 -> ROLLBACK -> I` 并在 `finally` 删表验无残留）与 `_replay_mysql_reference`（MySQL 8 双连接重放 `COM_QUERY`/`COM_STMT` 读取与四阶段 `SET SESSION time_zone` 轮换隔离并在 `finally` 删库验无残留）及 `_compare_with_references`。
   - libpq 三模式（`default`、`3.0`、`3.2`）与 raw wire 扩展同步两模式（`3.0`、`3.2`）均按阶段调用 `record_stage`，核验 `UPDATE 1` 写 13、首错 `23505` 冻结不被后续 `25P02` 覆盖、无伪成功帧、连续两次独立 `Sync` 保 `E`、每阶段原 M 读 `10`/`90`（`COM_QUERY` + `COM_STMT`）并轮换 `+00:00`/`+01:00`/`+02:00`/`+00:00` 后恢复且不串扰 PG `TimeZone`、`ROLLBACK` 恢复 `I` 后原连接合法查询读 `10`、重置前独立观察连接复核；DROP 前由 `pg_failed_independent_verify`（`category="cleanup"`）验净并调用 `mark_cleanup_verified`。
2. 已将冻结输入、断言矩阵、两次运行证据、计数、清理基线、缺口与脱敏证据索引回填至 `docs/rust/pg20-coexist/5-pg_failed.md`。
3. 未修改任何共享文件（`pkg/server/testdata/pg20_coexist_common.py`、`pkg/server/pg_client_integration_test.rs`、`plan.md`）。

## 验证与接受条件

从仓库根目录领取下述槽位后使用默认 features。首次观测、补断言后及局部修复后使用同一过滤器：

    env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_pg_failed -- --exact --nocapture --test-threads=1

验收结果：

- 首次基线观测（补断言前）：槽位 `slot-1`（`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`），退出码 `0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（`0.90s`），证据目录 `target/pg20-coexist-pg20_05_pg_failed-69603_57866_1-1798646597064`（`assertions=0`, `ref_replayed_unique=0`）。
- 补断言后双端参考验证（Run 1）与同输入重复复验（Run 2）：
  - 槽位：`slot-1`；绝对路径 `CARGO_TARGET_DIR`：`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`（锁已释放）
  - 参考实例：隔离临时 PG 18.4（`server_version_num = 180004`）+ MySQL 8.0.46（已停服删除）
  - 退出码：Run 1 `0`、Run 2 `0`
  - Rust 测试数：两次均为 `1 passed; 0 failed; 0 ignored; 1366 filtered out`（`1.37s` / `1.22s`）
  - 有效数（Run 1 & Run 2 完全一致）：`passed/unique/raw_case_records = 8/8/8`（`duplicate_case_ids = []`），`business_unique = 5`，`local_passed_unique = 5`，`reference_replayed_unique = 5`，`non_target_pg_diff_and_cleanup_unique = 5`，`full_diff_and_cleanup_unique = 0`，`stage_event_count = 37`，`assertion_count = 1714`，`cleanup_errors = []`，`failed = false`
  - 资源与清理基线：停服前 `drain_deadline_ms = 5000` / `drain_elapsed_ms = 0` / `resource_counts = [0, 0, 1]` / `copy_out_active_sessions = 0` / `table_guards = 0` / `query_guards = 0`；停服后 `post_close_resource_counts = [0, 0, 0]`，`pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 均已删除且经 `information_schema.schemata` 确认消失。
  - 脱敏证据目录：
    - Run 1：`target/pg20-coexist-pg20_05_pg_failed-71260_58085_1-1798646804820`
    - Run 2：`target/pg20-coexist-pg20_05_pg_failed-71330_58129_1-1798646806689`

## 结果与回顾

- 任务 5 的协议采集脚本、1714 条实测断言、PG 18.4 双连接与 MySQL 8.0.46 双连接参考重放、首错保护与独立 `Sync` 维持 `E` 校验、MySQL 时区轮换防串扰校验、独立观察连接验证及说明文档均已完成并通过连续两次实机复验，未发现 AsterSQL 失败事务隔离缺陷。
- 因本机缺少精确 PG 18.6（`180006`）参考构建且两目标文件均为开始前已存在的未跟踪文件，按 `plan.md` 与批次 1/2 约定不误提交未跟踪文件，保留状态为 `待回归` 并保留本任务文件；待提供 PG `180006` 实例复跑闭合 `full_diff_and_cleanup_unique = 5` 并在仓库层统一收敛未跟踪基线后完成最终提交与删卡。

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
