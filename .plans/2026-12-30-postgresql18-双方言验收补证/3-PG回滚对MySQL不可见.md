# 任务 3: PG回滚对MySQL不可见

先读并遵守[公共执行规则](plan.md)，按根 PLANS.md 维护本文件。

批次：【批次 2】 依赖：批次 1 的任务 1

状态：待回归

## 目的与来源

大计划 20 的原任务 3，对应[当前场景说明](../../docs/rust/pg20-coexist/3-pg_rollback.md)。每轮还原10；A BEGIN写12，A读12而M仍10；A ROLLBACK完成后双方均10。Simple/扩展路径分别证明实际写入与回滚，DROP前独立观察无残留。

## 文件和接口

- 已注册测试为 `pkg/server/pg_client_integration_test.rs` 中的 `pg_client_integration_test::pg20_coexist_pg_rollback`。沿用现有模块和 `run_pg20_coexist_probe`。
- 测试脚本为 `pkg/server/testdata/pg20_coexist_03_pg_rollback.py`，证据写回 `docs/rust/pg20-coexist/3-pg_rollback.md`。本项独占脚本和说明。
- SESSION-TXN。沿 `pkg/server/pg_session.rs` 的 `transaction_status`、`pkg/server/runtime.rs` 和 `pkg/session/runtime/transaction.rs` 查实际事务边界。相邻回归在 `pkg/server/pg_transaction_test.rs`，MySQL 侧在 `pkg/server/conn_test.rs`。本项未改动任何 Rust 生产或共享文件。

## 进度

- [x] (2026-12-30) 核对当前工作区、基线 SHA（`08f434412c6e638fb60914344f44df5da19aabab`）、本机参考环境（libpq 18.0、PostgreSQL 18.4、MySQL 8.0.46）和本项固定输入。
- [x] (2026-12-30) 记录首次基线运行，补齐 `pkg/server/testdata/pg20_coexist_03_pg_rollback.py` 的全部断言（`h.check`）、`task_id` 对齐、Wire Describe 3.0/3.2 探测、每轮 `UPDATE 1`/`0000000c`/MySQL `COM_QUERY`+`COM_STMT`/`ROLLBACK`/重置前独立连接核验，以及 PG 18.4 双连接与 MySQL 8.0.46 双连接真实参考重放。
- [x] (2026-12-30) 同输入连续两次使用隔离临时 PG 18.4 + MySQL 8.0.46 参考实例复验通过（退出码 0、1540 条断言、0 清理错误），回填 `docs/rust/pg20-coexist/3-pg_rollback.md`，并核查提交范围（两目标文件为开始前已存在的未跟踪文件，不整份误提交，保留工作区记录）。
- [ ] 待回归条件：提供 PostgreSQL 18.6（`server_version_num = 180006`）精确参考实例复跑以将 `full_diff_and_cleanup_unique` 从 0 闭合至 9，并在仓库层收敛既有未跟踪脚本与文档基线后完成最终提交与删卡。

## 发现

- 2026-12-30 静态与首次基线观测（`slot-1`，证据目录 `target/pg20-coexist-pg20_03_pg_rollback-74786_56329_1-1798645351863`）：
  - 原脚本 `task_id` 为 `"pg20_coexist_03_pg_rollback"`，与 Rust `task_id = "pg20_03_pg_rollback"` 不一致；使用裸 `assert` 导致 `assertion_count = 0`；未写阶段事件（`stage_event_count = 0`）；将 `pg_rollback_independent_verify` 误归入 `business` 导致 `local_passed_unique = 10`；仅打开参考连接未做真实回滚重放（`ref_replayed_unique = 0`）；Extended 路径缺少 MySQL `COM_STMT_PREPARE/EXECUTE` 观察、Simple 路径缺少事务内二进制 `0000000c` 读核验及每轮重置前独立连接原值核验。
  - 沙盒内本地 TCP `127.0.0.1` 连接被拦截（`Operation not permitted`），实机运行与临时参考库启停需使用 `BypassSandbox`。
- 2026-12-30 补断言与双参考复验发现（`slot-4`，Run 1 与 Run 2 连续两次均通过）：
  - AsterSQL 跨方言事务回滚行为完全正常，无生产 bug 需改 Rust 代码。
  - 差分结果：PostgreSQL 18.4（`server_version_num = 180004`）双连接重放的 Simple、`PQprepare`/`PQdescribePrepared`/`PQexecPrepared`、二进制 `PQexecParams` 三条路径在命令标签（`UPDATE 1`/`ROLLBACK`）、`cmd_tuples = "1"`、事务内 `0000000c`、回滚后 `0000000a`、可见性隔离及列元数据（`name="v"`、`oid=23`、`size=4`、`mod=-1`、`attribute=2`）均完全一致，仅实例分配的 `table` OID 不同（local `1073742146` vs ref `16388`）。
  - MySQL 8.0.46 双连接重放的回滚可见性与 `COM_QUERY`/`COM_STMT_PREPARE/EXECUTE` 列元数据（`name`/`type_code`/`charset`/`decimals`/`length`/`flags`）与本地完全一致（`com_query_metadata_deltas = {}`，`com_stmt_metadata_deltas = {}`）。
  - 已核查两次运行的 `events.jsonl`、`summary.json`、`cleanup_report.json` 无敏感凭证/DSN 泄露，临时目录 `/tmp/pg20_ref_t03.*` 与槽位锁 `slot-4.lock` 均已清除。

## 决策

- 2026-12-30 规划时决定复用原测试入口，复用第 1 项交接的证据格式与清理，独立重放本项输入。
- 2026-12-30 决定在保留全部已有变体名称（`pg_rollback_simple_*`、`pg_rollback_extended_prepared_*`、`pg_rollback_extended_binary_*`、`pg_rollback_independent_verify`）的前提下，把 `pg_rollback_independent_verify` 归类为 `category="cleanup"`，补充 `pg_rollback_wire_describe_{3.0,3.2}`（`category="probe"`），并补齐每轮有序行、二进制 `0000000c`/`0000000a`、MySQL `COM_STMT` 及重置前独立观察连接核验。
- 2026-12-30 核对 Git 状态后决定不创建提交并保持本任务为 `待回归`：原因一是本项独占修改的两个文件（`pkg/server/testdata/pg20_coexist_03_pg_rollback.py` 与 `docs/rust/pg20-coexist/3-pg_rollback.md`）均属于开始前已存在的未跟踪文件（`??`），按 `plan.md`「不可将开始前的未跟踪脚本或共用文件整份误提交，无法分离时保留记录」不能整份提交；原因二是本机缺少 PostgreSQL 18.6（`180006`）精确参考构建导致 `full_diff_and_cleanup_unique = 0`。本项本地、双端参考（PG 18.4 + MySQL 8.0.46）与清理证据均已闭合，不阻塞后续批次。

## 实施与恢复

1. 已升级 `pkg/server/testdata/pg20_coexist_03_pg_rollback.py`：
   - 对齐 `task_id = "pg20_03_pg_rollback"`、`CAPABILITY = "SESSION-TXN.pg_rollback_to_mysql"`，全部断言切至 `h.check(...)`。
   - 新增 `_verify_mapping_and_identity`（记录完整会话身份、隔离级别、`search_path`、`sql_mode`、`information_schema.tables` 及 `D.t`/`E.t` 有序初态）与 `_collect_wire_describe_evidence`（3.0 / 3.2 `category="probe"`）。
   - 新增 `_replay_pg_reference`（PG 双连接重放 Simple / Extended Prepared / Extended Binary 回滚并在 `finally` 删表验无残留）与 `_replay_mysql_reference`（MySQL 8 双连接重放回滚可见性与 `COM_QUERY`/`COM_STMT` 读取并在 `finally` 删库验无残留）及 `_compare_with_references`。
   - 三条协议路径 × 三种协议模式（`default`、`3.0`、`3.2`）均按阶段调用 `record_stage`，每轮核 `UPDATE 1` / `cmd_tuples="1"`、A 在 `T` 内读 `0000000c`、M 以 `COM_QUERY` 与 `COM_STMT` 读 `10`、`ROLLBACK` 响应及 `I`、先经 `_verify_independent_observers` 验证回滚原值再允许 `reset_business_rows` 并复核；DROP 前由 `pg_rollback_independent_verify`（`category="cleanup"`）验净并调用 `mark_cleanup_verified`。
2. 已将冻结输入、断言矩阵、两次运行证据、计数、清理基线、缺口与脱敏证据索引回填至 `docs/rust/pg20-coexist/3-pg_rollback.md`。
3. 未修改任何共享文件（`pkg/server/testdata/pg20_coexist_common.py`、`pkg/server/pg_client_integration_test.rs`、`plan.md`）。

## 验证与接受条件

从仓库根目录领取下述槽位后使用默认 features。首次观测、补断言后及局部修复后使用同一过滤器：

    env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_pg_rollback -- --exact --nocapture --test-threads=1

验收结果：

- 首次基线观测（补断言前）：槽位 `slot-1`（`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`），退出码 `0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（`3.18s`），证据目录 `target/pg20-coexist-pg20_03_pg_rollback-74786_56329_1-1798645351863`（`assertions=0`, `ref_replayed_unique=0`）。
- 补断言后双端参考验证（Run 1）与同输入重复复验（Run 2）：
  - 槽位：`slot-4`；绝对路径 `CARGO_TARGET_DIR`：`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-4`（锁已释放）
  - 参考实例：隔离临时 PG 18.4（`server_version_num = 180004`）+ MySQL 8.0.46（已停服删除）
  - 退出码：Run 1 `0`、Run 2 `0`
  - Rust 测试数：两次均为 `1 passed; 0 failed; 0 ignored; 1366 filtered out`（`1.57s` / `1.32s`）
  - 有效数（Run 1 & Run 2 完全一致）：`passed/unique/raw_case_records = 12/12/12`（`duplicate_case_ids = []`），`business_unique = 9`，`local_passed_unique = 9`，`reference_replayed_unique = 9`，`non_target_pg_diff_and_cleanup_unique = 9`，`full_diff_and_cleanup_unique = 0`，`stage_event_count = 41`，`assertion_count = 1540`，`cleanup_errors = []`，`failed = false`
  - 资源与清理基线：停服前 `drain_deadline_ms = 5000` / `drain_elapsed_ms = 0` / `resource_counts = [0,0,1]`（Run 1）与 `[0,0,0]`（Run 2）/`copy_out_active_sessions = 0`/`table_guards = 0`/`query_guards = 0`；停服后 `post_close_resource_counts = [0,0,0]`，`pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 均已删除且经 `information_schema.schemata` 确认消失。
  - 脱敏证据目录：
    - Run 1：`target/pg20-coexist-pg20_03_pg_rollback-67101_57351_1-1798646317683`
    - Run 2：`target/pg20-coexist-pg20_03_pg_rollback-67188_57405_1-1798646320663`

## 结果与回顾

- 任务 3 的协议采集脚本、1540 条实测断言、PG 18.4 双连接与 MySQL 8.0.46 双连接参考重放、独立连接回滚原值验证及说明文档均已完成并通过连续两次实机复验，未发现 AsterSQL 回滚可见性缺陷。
- 因本机缺少精确 PG 18.6（`180006`）参考构建且两目标文件均为开始前已存在的未跟踪文件，按 `plan.md` 与任务 1 约定不误提交未跟踪文件，保留状态为 `待回归` 并保留本任务文件；待提供 PG `180006` 实例复跑闭合 `full_diff_and_cleanup_unique = 9` 并在仓库层统一收敛未跟踪基线后完成最终提交与删卡。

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
