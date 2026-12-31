# 任务 2: MySQL提交对PG可见

先读并遵守[公共执行规则](plan.md)，按根 PLANS.md 维护本文件。

批次：【批次 2】 依赖：批次 1 的任务 1

状态：待回归

## 目的与来源

大计划 20 的原任务 2，对应[当前场景说明](../../docs/rust/pg20-coexist/2-mysql_commit.md)。交换写入者，M BEGIN把v从10改11，M见11，A在新的观察请求见10；COMMIT响应后A/M均见11。M普通查询与COM_STMT参数化写入分别采证，A使用新观察事务，不沿用旧快照。

## 文件和接口

- 已注册测试为 `pkg/server/pg_client_integration_test.rs` 中的 `pg_client_integration_test::pg20_coexist_mysql_commit`（`task_id = "pg20_02_mysql_commit"`）。沿用现有模块和 `run_pg20_coexist_probe`。
- 测试脚本为 `pkg/server/testdata/pg20_coexist_02_mysql_commit.py`，证据写回 `docs/rust/pg20-coexist/2-mysql_commit.md`。本项独占脚本和说明，未修改 `pkg/server/testdata/pg20_coexist_common.py`、`pkg/server/pg_client_integration_test.rs` 或 `plan.md`。
- SESSION-TXN。沿 `pkg/server/pg_session.rs` 的 `transaction_status`、`pkg/server/runtime.rs` 和 `pkg/session/runtime/transaction.rs` 查实际事务边界。相邻回归在 `pkg/server/pg_transaction_test.rs`，MySQL 侧在 `pkg/server/conn_test.rs`。本轮实测双入口提交可见性与事务状态位均与参考端一致，无生产代码缺陷，未改生产代码。

## 进度

- [x] (2026-12-30) 核对当前工作区、基线 SHA（`08f434412c6e638fb60914344f44df5da19aabab`）、本机参考工具（libpq 18.0、PostgreSQL 18.4、MySQL 8.0.46）和本项固定输入。
- [x] (2026-12-30) 记录首次基线运行，补齐 `pkg/server/testdata/pg20_coexist_02_mysql_commit.py` 与 `docs/rust/pg20-coexist/2-mysql_commit.md` 的阶段事件、会话上下文、完整有序行、MySQL 事务状态位与 `affected_rows == 1`、PG Simple/文本参数/二进制参数/Prepared 重新 Bind（`0000000a`/`0000000b`）、还原前独立新连接核验及 MySQL 8.0.46 双连接 + PG 18.4 真实参考重放。
- [x] (2026-12-30) 同输入连续两次使用隔离临时 PG 18.4 + MySQL 8.0.46 参考实例复验通过（退出码 0、1519 条断言、0 清理错误），并核查清理与提交范围（两个目标文件均为开始前已存在的未跟踪文件，按公共规则不整份误提交并保留记录）。
- [ ] 待回归条件：提供 PostgreSQL 18.6（`server_version_num = 180006`）精确参考实例复跑以将 `full_diff_and_cleanup_unique` 从 0 闭合至 6，并在仓库基线收敛未跟踪脚本/文档后执行独立提交与删卡。

## 发现

- 2026-12-30 静态核对：`main` 使用 `open_pg_reference` 与 `open_mysql_reference`，但只打开连接不能证明提交语义；脚本使用裸 `assert`（`assertion_count = 0`）、`task_id` 写为 `pg20_coexist_02_mysql_commit` 而非 Rust 传入的 `pg20_02_mysql_commit`，`mysql_commit_final_clean_state` 混计入 `business_unique`（7 项）。
- 2026-12-30 首次基线运行（`slot-1`，无参考端，证据目录 `target/pg20-coexist-pg20_02_mysql_commit-66966_57322_1-1798646290338`）：退出码 `0`（`1 passed`），但 `assertions=0`、`stage_event_count=0`、`ref_replayed_unique=0`、`gaps=2`，且沙盒内连接 `127.0.0.1` 报 `Operation not permitted`（仅在 `BypassSandbox` 下允许本地 TCP 与参考实例运行）。
- 2026-12-30 双端参考差分实测（MySQL 8.0.46 + PG 18.4）：
  - MySQL 侧（`COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE/CLOSE`）：AsterSQL 与 MySQL 8.0.46 双连接参考在 `affected_rows = 1`、`warnings = 0`、事务状态位转换（local `begin=3, update=3, commit=2` vs ref `begin=3, update=3, commit=2`，即 `0x0003 = IN_TRANS|AUTOCOMMIT` 转 `0x0002 = AUTOCOMMIT`）以及 `ColumnDefinition41` 全部字段（`name`/`type_code=0x03`/`charset=63`/`decimals=0`/`length`/`flags`）完全一致（`column_metadata_deltas = {}`）。
  - PG 侧（Simple、`PQexecParams` 文本/二进制、`PQprepare`/`PQdescribePrepared`/`PQexecPrepared` 跨 `default`/`3.0`/`3.2`）：提交前后二进制原始载荷精确为 `0000000a`（10）与 `0000000b`（11），与 PG 18.4 参考完全一致；字段 `name="v"`/`oid=23`/`size=4`/`format`/`mod=-1`/`attribute=2`、命令标签与 `cmd_tuples` 完全一致，仅实例分配的 `table` OID 不同（local `1073742146` vs ref `16384`），属正常对象 ID 差异。

## 决策

- 2026-12-30 规划时决定复用原测试入口与第 1 项交接的证据格式与清理，独立重放本项输入。
- 2026-12-30 决定在 `pg20_coexist_02_mysql_commit.py` 中：
  - 将 `task_id` 对齐为 `"pg20_02_mysql_commit"`，统一通过 `h.check` 累计真实断言数；
  - 将 `mysql_commit_wire_describe_{3.0,3.2}` 归类为 `probe`、`mysql_commit_final_clean_state` 归类为 `cleanup`，保持有效唯一业务场景数为精确 6 项（`com_query` / `com_stmt` × `default` / `3.0` / `3.2`）；
  - 每次 `COMMIT` 后先建独立新连接核验 `11`（含二进制 `0000000b`）与哨兵 `90`，再还原 `10` 并经独立新连接复核 `10`（`0000000a`）/ `90`；
  - 不触碰共享文件 `pg20_coexist_common.py` 与 `pg_client_integration_test.rs`，避免与同批次任务 13、22 并发冲突。
- 2026-12-30 核对 Git 状态后决定不创建提交并保持本任务为 `待回归`：原因一是本项独占修改的两个文件（`pkg/server/testdata/pg20_coexist_02_mysql_commit.py`、`docs/rust/pg20-coexist/2-mysql_commit.md`）均为本任务开始前即存在的未跟踪文件（`??`），按 `plan.md`「不可将开始前的未跟踪脚本或共用文件整份误提交，无法分离时保留记录」不能整份提交；原因二是本机仅有 PG 18.4（`180004`），缺失精确 PG 18.6（`180006`）参考实例导致 `full_diff_and_cleanup_unique = 0`。

## 实施与恢复

1. 已升级 `pkg/server/testdata/pg20_coexist_02_mysql_commit.py`：
   - 新增 `_assert_mysql_tx_flag`、`_read_pg_v_prepared`、`_read_mysql_v_stmt`、`_verify_mapping_and_identity`、`_verify_independent_observers`、`_collect_wire_describe_evidence`、`_replay_mysql_reference`（MySQL 8.0.46 双独立连接 `COM_QUERY` + `COM_STMT_EXECUTE`）、`_replay_pg_reference`（PG 18.4 观察协议与 `0000000a`/`0000000b` 校准）与 `_compare_with_references`。
   - 为每轮业务路径完整记录 5 个阶段（`init_and_mapping`、`begin_and_update`、`uncommitted_observe`、`commit_and_post_commit_observe`、`independent_observer_and_restore`）、双方言会话上下文与 `SELECT id, v FROM <限定表> ORDER BY id` 有序行。
   - 全部 `finally` 路径均回滚未完成事务、关闭预处理语句、删除参考端专用对象并核查消失，最后由独立连接验证终态并调用 `h.mark_cleanup_verified(business_case_ids)`。
2. 已完整回填 `docs/rust/pg20-coexist/2-mysql_commit.md` 的冻结输入、逐方言断言、基线与双端参考实测数据、有效计数表、清理基线、缺口与脱敏证据索引。

## 验证与接受条件

从仓库根目录领取下述槽位后使用默认 features。首次观测、补断言后及复验使用同一过滤器：

    env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_mysql_commit -- --exact --nocapture --test-threads=1

验收结果：

- 首次基线运行：`slot-1`（`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`，锁已释放），退出码 `0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`，`assertions=0`、`ref_replayed_unique=0`（暴露待补齐缺口）。
- 补断言后完整双端参考运行（RUN 1）与同输入重复复验（RUN 2）：
  - 槽位：`slot-2`；绝对路径 `CARGO_TARGET_DIR`：`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-2`（锁已释放）
  - 退出码：`0`（RUN 1 与 RUN 2 均退出码 `0`）
  - Rust 测试数：`1 passed; 0 failed; 0 ignored; 1366 filtered out`（RUN 1 `1.46s`，RUN 2 `1.19s`）
  - 有效数：`passed/unique/raw_case_records = 9/9/9`（`duplicate_case_ids = []`），`business_unique = 6`，`local_passed_unique = 6`，`reference_replayed_unique = 6`（MySQL 8.0.46 双连接 + PG 18.4），`non_target_pg_diff_and_cleanup_unique = 6`，`full_diff_and_cleanup_unique = 0`，`stage_event_count = 29`，`assertion_count = 1519`，`cleanup_errors = []`
  - 清理与资源基线：停服前 `drain_deadline_ms = 5000` / `drain_elapsed_ms = 0` / RUN 1 `resource_counts = [0, 0, 1]`、RUN 2 `[0, 0, 0]` / `running_workers = 0` / `open_contexts = 0` / `active_executing_queries = 0` / `copy_out_active_sessions = 0` / `table_guards = 0` / `query_guards = 0`；停服后 `post_close_resource_counts = [0, 0, 0]`，`pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 均已删除且经 `information_schema.schemata` 验证消失；`/tmp/pg20_ref_t02.*` 临时参考目录已清除，事件日志经检查无 DSN/口令泄漏。
  - 脱敏证据目录（交大计划 21）：
    - 首次完整双端参考：`target/pg20-coexist-pg20_02_mysql_commit-69011_57714_1-1798646553283`
    - 重复复验：`target/pg20-coexist-pg20_02_mysql_commit-69110_57763_1-1798646556227`

## 结果与回顾

- 任务 2 脚本与说明文档均已完成补证并通过连续两次带 MySQL 8.0.46 双连接 + PG 18.4 真实参考重放的实机验证，本地 6 项业务场景、2 项 wire describe 探测、1 项清理校验和 1519 条断言全部通过，零清理错误，无生产代码缺陷。
- 按 `plan.md` 与 `do-task-plans` 规则保留 `待回归` 状态与本任务文件，不误提交开始前已存在的未跟踪文件：待提供 PG `180006` 参考实例复跑闭合 `full_diff_and_cleanup_unique = 6`，并在仓库层统一处理既有未跟踪文件基线后完成最终提交与删卡。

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
