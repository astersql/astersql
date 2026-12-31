# 任务 6: MySQL错误事务不污染PG

先读并遵守[公共执行规则](plan.md)，按根 PLANS.md 维护本文件。

批次：【批次 2】 依赖：批次 1 的任务 1

状态：待回归

## 目的与来源

大计划 20 的原任务 6，对应[当前场景说明](../../docs/rust/pg20-coexist/6-mysql_failed.md)。M BEGIN写13再重复主键，保存本方言错误号/SQLSTATE与事务状态，A仍读10且PG合法查询和设置成功。M显式ROLLBACK后双方10且M恢复；不套用PG的E或25P02。

## 文件和接口

- 已注册测试为 `pkg/server/pg_client_integration_test.rs` 中的 `pg_client_integration_test::pg20_coexist_mysql_failed`。沿用现有模块和 `run_pg20_coexist_probe`（Rust `task_id = "pg20_06_mysql_failed"`）。
- 测试脚本为 `pkg/server/testdata/pg20_coexist_06_mysql_failed.py`，证据写回 `docs/rust/pg20-coexist/6-mysql_failed.md`。本项独占脚本和说明，未修改任何共享 Rust 或共用 Python 文件。
- SESSION-TXN-FAILED。已静态核对 `pkg/server/pg_session.rs:455` 的 `transaction_status`、`pkg/server/pg_session.rs:889-925` 的 `application_name` `SHOW`/`SET`/`RESET` 与 `ParameterStatus` 推送、`pkg/server/pg_session.rs:1442` 的 `current_setting`、`pkg/server/runtime.rs:780` 的 `open_ctx_with_dialect`，以及相邻回归 `pkg/server/pg_transaction_test.rs`、`pkg/server/conn_test.rs`。本轮实测无生产 bug，未改动生产 Rust 代码。

## 进度

- [x] (2026-12-30) 核对当前工作区、基线 SHA（`08f434412c6e638fb60914344f44df5da19aabab`）、本机工具与参考构建（libpq 18.0 `180000`、PostgreSQL 18.4 `180004`、MySQL 8.0.46）及本项固定输入；确认 `rustcodegraph` 未安装并按技能回退 `rg` 与文件读取。
- [x] (2026-12-30) 记录首次基线运行，补齐 `pkg/server/testdata/pg20_coexist_06_mysql_failed.py` 全部断言（`h.check`）、`task_id` 对齐、分阶段事件、Wire Describe 3.0/3.2 探测、MySQL `COM_QUERY` 与 `COM_STMT` 双路径 1062/23000 诊断与冲突后保留 13 及 `IN_TRANS` 校验、PG A 逐段读取（Simple + Params 文本/二进制 + Prepared 新 Bind 文本/二进制 + 有序行）与 `application_name` 设置/回读/恢复初值及 `I` 校验、重置前独立观察连接核验，以及 MySQL 8.0.46 双独立连接与 PG 18.4 真实参考重放。
- [x] (2026-12-30) 使用隔离临时 PG 18.4 + MySQL 8.0.46 参考实例同输入连续两次复验通过（退出码 0、2642 条断言、0 清理错误、无敏感信息落盘），回填 `docs/rust/pg20-coexist/6-mysql_failed.md`，并核查提交范围保留工作区记录。
- [ ] 待回归条件：提供 PostgreSQL 18.6（`server_version_num = 180006`）精确参考实例复跑以将 `full_diff_and_cleanup_unique` 从 0 闭合至 6，并在仓库层完成对开始前已存在未跟踪文件的基线收敛后再统一提交与删卡。

## 发现

- 2026-12-30 静态核对与首次基线观测（`slot-1`，证据目录 `target/pg20-coexist-pg20_06_mysql_failed-70057_57952_1-1798646655485`）：
  - 原脚本 `task_id` 设为 `"pg20_coexist_06_mysql_failed"` 与 Rust `PG20_TASK_ID = "pg20_06_mysql_failed"` 不一致；
  - 原脚本全部使用原生 `assert`，导致 `assertion_count = 0`、`stage_event_count = 0`；
  - `_run_reference_probes` 仅探测 `application_name`、版本和自动提交，未做 MySQL 冲突事务重放与 PG 观察/设置参考差分（`ref_replayed_unique = 0`）；
  - 缺少 `COM_QUERY`/`COM_STMT` 全阶段 `SERVER_STATUS_IN_TRANS` 校验、PG 文本/二进制扩展协议与逐段 `application_name` 恢复初值回读、Wire Describe 探测、重置前独立观察连接核验及 `cleanup` 分类终检。
  - 沙盒内本地 TCP `127.0.0.1` 连接触发 `Operation not permitted`，实机集成测试与隔离临时参考库启停需在独立命令中使用 `BypassSandbox`，Python 语法检查与仓库核查留在沙盒内执行。
- 2026-12-30 补断言与双端参考复验发现（Run 1 `slot-2` 与 Run 2 `slot-1` 连续两次均通过）：
  - AsterSQL 跨方言 MySQL 失败事务隔离行为完整符合契约：MySQL 重复主键冲突在 `COM_QUERY` 与 `COM_STMT_EXECUTE` 下均返回 `1062`/`23000`（非 `25P02`）、无伪成功帧、保持 `SERVER_STATUS_IN_TRANS` 置位并保留未提交值 `13`，PG A 全程维持 `I` 且读写与 `application_name` 设置/恢复不受污染，显式 `ROLLBACK` 后双方恢复 `10` 且哨兵 `E.t` 始终为 `90`，无生产代码 bug。
  - MySQL 8.0.46 双独立连接参考重放与本地在 `COM_QUERY`、`COM_STMT` 两条路径的 `error_code = 1062`、`sqlstate = "23000"`、冲突后事务内保留 `13` 与 `IN_TRANS` 状态位转换、显式 `ROLLBACK` 后同一准备 `SELECT` 恢复 `10` 及 `ColumnDefinition41` 元数据（`name`/`type_code`/`charset`/`decimals`/`length`/`flags`/`warnings=0`）完全一致（`metadata_deltas = {}`）。
  - PostgreSQL 18.4（`server_version_num = 180004`）参考重放与本地 PG 观察端在 Simple Q、`PQexecParams`（文本/二进制）、`PQprepare`/`PQdescribePrepared`/新 Bind `PQexecPrepared`（文本/二进制）及 `SET`/`SHOW`/`current_setting`/`PQparameterStatus`/`RESET application_name` 上核心语义与列元数据（`name="v"`/`oid=23`/`size=4`/`mod=-1`/`attribute=2`）完全一致，仅实例分配的 `table` OID 不同（local `1073742146` vs ref `16384`）。
  - 已核查两次运行的 `events.jsonl`、`summary.json`、`cleanup_report.json` 无 DSN/口令/取消密钥泄露，临时参考目录 `/tmp/pg20_ref_t06.*` 与本项槽位锁均已清理。

## 决策

- 2026-12-30 规划时决定复用原测试入口。复用第 1 项交接的证据格式与清理，独立重放本项输入。
- 2026-12-30 实施决策：严格遵守批次 2 并发隔离，仅修改本项独占文件 `pkg/server/testdata/pg20_coexist_06_mysql_failed.py`、`docs/rust/pg20-coexist/6-mysql_failed.md` 与本任务文件，不触碰 `pg20_coexist_common.py`、`pg_client_integration_test.rs` 或 `plan.md`。保留已有 6 项业务用例 ID（`t6_com_query_dup_pk_{default,3.0,3.2}`、`t6_com_stmt_dup_pk_{default,3.0,3.2}`），将 Wire Describe 探测归类 `category="probe"`、末尾独立连接终检归类 `category="cleanup"`。
- 2026-12-30 提交与状态决策：核查 `git status` 确认 `pkg/server/testdata/pg20_coexist_06_mysql_failed.py` 与 `docs/rust/pg20-coexist/6-mysql_failed.md` 均为开始前已存在的未跟踪文件（`??`），按 `plan.md`「不可将开始前的未跟踪脚本或共用文件整份误提交，无法分离时保留记录」不创建提交；同时本机缺少 PG 18.6（`180006`）参考构建导致 `full_diff_and_cleanup_unique = 0`。因此将任务状态置为 `待回归` 并保留本文件，不误删卡。

## 实施与恢复

1. 已升级 `pkg/server/testdata/pg20_coexist_06_mysql_failed.py`：
   - 对齐 `task_id = "pg20_06_mysql_failed"`、`CAPABILITY = "SESSION-TXN-FAILED.mysql_failed_txn_does_not_pollute_pg"`，全部断言通过 `h.check(...)` 累计；
   - 新增 `_verify_mapping_and_identity`（记录完整会话身份、初始 `application_name`、隔离级别、`search_path`、`sql_mode`、`information_schema.tables` 及 `D.t`/`E.t` 有序初态）与 `_collect_wire_describe_evidence`（`3.0`/`3.2` `category="probe"`）；
   - 新增 `_replay_mysql_reference`（MySQL 8.0.46 双独立连接重放 `COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE` 的 `UPDATE 13` → `INSERT (1, 99)` `1062`/`23000` → 冲突后写入者留 `13` 观察者看 `10` → `ROLLBACK` 恢复 `10` 与重连复核，并在 `finally` 删库验消失）和 `_replay_pg_reference`（PG 观察读取与 `application_name` 设置/恢复契约重放并在 `finally` 删表验消失）及 `_compare_with_references`；
   - 本地 3 协议模式（`default`/`3.0`/`3.2`）× 2 路径（`COM_QUERY`、`COM_STMT`）共 6 项唯一业务场景完整记录分阶段事件，逐段让 PG A 查数据（Simple + Params 文本/二进制 + Prepared 新 Bind 文本/二进制 + 有序行）、设置/回读/恢复 `application_name` 并确认 `I`，每次回滚后先建独立观察连接核查再还原基线并复核；
   - 末尾独立观察终检 `t6_final_clean_state`（`category="cleanup"`）并标记 `h.mark_cleanup_verified(business_case_ids)`。
2. 已更新 `docs/rust/pg20-coexist/6-mysql_failed.md` 回填实际命令、槽位、退出码、测试数、唯一场景数、断言数、资源归零基线、缺口与脱敏证据索引。

## 验证与接受条件

从仓库根目录领取下述槽位后使用默认 features。首次观测、补断言后及局部修复后使用同一过滤器：

    env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_mysql_failed -- --exact --nocapture --test-threads=1

验收结果：

- 语法检查（沙盒内）：`python3 -B -m py_compile pkg/server/testdata/pg20_coexist_06_mysql_failed.py` 退出码 `0`。
- 首次基线观测（补断言前）：槽位 `slot-1`（`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`），退出码 `0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（`1.01s`），证据目录 `target/pg20-coexist-pg20_06_mysql_failed-70057_57952_1-1798646655485`（`assertions=0`, `ref_replayed_unique=0`）。
- 补断言后双端参考验证（Run 1）与同输入重复复验（Run 2）：
  - 槽位与绝对路径 `CARGO_TARGET_DIR`：
    - Run 1：`slot-2`（`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-2`，锁已释放）
    - Run 2：`slot-1`（`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`，锁已释放）
  - 参考实例：隔离临时 `/tmp/pg20_ref_t06.XXXXXX` 内启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46（退出 `trap` 已停服并删除临时目录，核查无敏感信息落盘）。
  - 退出码：Run 1 `0`（`1.31s`），Run 2 `0`（`1.52s`）。
  - Rust 测试数：两次均为 `1 passed; 0 failed; 0 ignored; 1366 filtered out`。
  - 有效数（Run 1 & Run 2 完全一致）：`passed/unique/raw_case_records = 9/9/9`（`duplicate_case_ids = []`），`business_unique = 6`，`local_passed_unique = 6`，`reference_replayed_unique = 6`（MySQL 8.0.46 + PG 18.4），`non_target_pg_diff_and_cleanup_unique = 6`，`full_diff_and_cleanup_unique = 0`，`stage_event_count = 32`（`events.jsonl` 共 41 行），`assertion_count = 2642`，`failed = false`，`cleanup_errors = []`。
  - 资源与清理基线：停服前 `drain_deadline_ms = 5000` / `drain_elapsed_ms = 0` / Run 1 `resource_counts = [0, 0, 1]`、Run 2 `[0, 0, 0]` / `running_workers = 0` / `open_contexts = 0` / `active_executing_queries = 0` / `copy_out_active_sessions = 0` / `table_guards = 0` / `query_guards = 0`；停服后 `post_close_resource_counts = [0, 0, 0]`，`pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 均已删除并经 `information_schema.schemata` 验证消失。
  - 脱敏证据目录：
    - Run 1：`target/pg20-coexist-pg20_06_mysql_failed-72757_58287_1-1798646933934`
    - Run 2：`target/pg20-coexist-pg20_06_mysql_failed-73433_58381_1-1798646989166`

## 结果与回顾

- 任务 6 全部脚本断言（2642 条）、MySQL 8.0.46 双连接冲突与 PG 18.4 观察/设置参考重放、元数据差分、逐段 PG `application_name` 恢复与独立连接清理核验及证据文档均已完成并通过连续两次同输入实机复验，未修改任何共享文件，无生产代码缺陷。
- 缺口：`exact_pg18_6_reference (observed server_version_num=180004, target=180006)` 与 `CreateAnalyzeSession` 测试存储（RealTiKV 在范围外）。
- 提交状态：未提交（`pkg/server/testdata/pg20_coexist_06_mysql_failed.py` 与 `docs/rust/pg20-coexist/6-mysql_failed.md` 为开始前已存在的未跟踪文件，按 `plan.md` 不可整份误提交，已保留工作区记录并置任务状态为 `待回归`）。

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
