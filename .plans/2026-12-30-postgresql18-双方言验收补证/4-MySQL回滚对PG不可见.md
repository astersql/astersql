# 任务 4: MySQL回滚对PG不可见

先读并遵守[公共执行规则](plan.md)，按根 PLANS.md 维护本文件。

批次：【批次 2】 依赖：批次 1 的任务 1

状态：待回归

## 目的与来源

大计划 20 的原任务 4，对应[当前场景说明](../../docs/rust/pg20-coexist/4-mysql_rollback.md)。M BEGIN写12，M读12而A新观察仍10；M ROLLBACK后双方均10。普通及准备协议写入分别运行；不能把未执行写入或旧快照误判为回滚成功。

## 文件和接口

- 已注册测试为 `pkg/server/pg_client_integration_test.rs` 中的 `pg_client_integration_test::pg20_coexist_mysql_rollback`。沿用现有模块和 `run_pg20_coexist_probe`（Rust `task_id = "pg20_04_mysql_rollback"`）。
- 测试脚本为 `pkg/server/testdata/pg20_coexist_04_mysql_rollback.py`，证据写回 `docs/rust/pg20-coexist/4-mysql_rollback.md`。本项独占脚本和说明，未修改任何共享 Rust 或共用 Python 文件。
- SESSION-TXN。已静态核对 `pkg/server/pg_session.rs:455` 的 `transaction_status`、`pkg/server/runtime.rs:780/1201` 的 `open_ctx_with_dialect`/`run_session_worker`、`pkg/server/conn.rs:77/3144` 的 `SERVER_STATUS_IN_TRANS` 及相邻测试 `pkg/server/pg_transaction_test.rs`、`pkg/server/conn_test.rs`。本轮实测无生产 bug，未改动生产 Rust 代码。

## 进度

- [x] (2026-12-30) 核对当前工作区、基线 SHA（`08f434412c6e638fb60914344f44df5da19aabab`）、本机工具与参考构建（Python 3.12.11、libpq 18.0 `180000`、PostgreSQL 18.4 `180004`、MySQL 8.0.46）及本项固定输入；确认 `rustcodegraph` 未安装并按技能回退 `rg` 与文件读取。
- [x] (2026-12-30) 完成首次现状运行观测，补齐 `pkg/server/testdata/pg20_coexist_04_mysql_rollback.py` 全部断言、分阶段取证、MySQL 8.0.46 双独立连接参考回滚重放、PG 18.4 观察协议参考重放、同一准备对象回滚后再读及关闭后重连复核，并更新 `docs/rust/pg20-coexist/4-mysql_rollback.md`。
- [x] (2026-12-30) 使用隔离临时 PG 18.4 + MySQL 8.0.46 参考实例同输入连续两次复验通过（退出码 0、1639 条断言、0 清理错误、无敏感信息落盘），核查提交范围并保留工作区记录。
- [ ] 待回归条件：提供 PostgreSQL 18.6（`server_version_num = 180006`）精确参考实例复跑以将 `full_diff_and_cleanup_unique` 从 0 闭合至 6，并在仓库层完成对开始前已存在未跟踪文件的基线收敛后再统一提交与删卡。

## 发现

- 2026-12-30 首次现状运行观测（`target/pg20-coexist-pg20_04_mysql_rollback-66732_57285_1-1798646268455/`）：
  - 原脚本 `task_id` 设为 `"pg20_coexist_04_mysql_rollback"` 与 Rust `PG20_TASK_ID = "pg20_04_mysql_rollback"` 不一致；
  - 原脚本全部使用原生 `assert`，导致 `assertion_count = 0`、`stage_event_count = 0`；
  - 原脚本仅调用 `open_pg_reference`/`open_mysql_reference`，未做参考端真实回滚重放；
  - 原脚本未为清理核验标注 `category="cleanup"`，使 `mysql_rollback_independent_verify` 混计入 `business_unique = 7`；
  - 缺少 `SERVER_STATUS_IN_TRANS` 状态位断言、完整有序行 `SELECT id, v FROM ... ORDER BY id`、PG 准备语句新 Bind 文本/二进制比对、raw wire Describe 探测及 `COM_STMT_CLOSE` 后重连复核。
- 2026-12-30 环境与运行期实测发现：
  - 沙盒内访问 `127.0.0.1` 触发 `Operation not permitted`，实机集成测试与隔离临时参考库启停需在独立命令中使用 `BypassSandbox`，语法检查与仓库核查留在沙盒内执行。
  - MySQL 8.0.46 双独立连接参考重放与本地 AsterSQL Server 在 `COM_QUERY` 与 `COM_STMT_PREPARE/EXECUTE` 两条路径下的 `affected_rows == 1`、`SERVER_STATUS_IN_TRANS` 状态位转换（`True -> True -> True -> False -> False`）、回滚后同准备对象再读、关闭对象后重连复核、以及 ColumnDefinition41 元数据（`name="v"`, `type_code=0x03`, `charset=63`, `decimals=0`, `length`, `flags`, `warnings=0`）完全一致（`metadata_deltas = {}`）。
  - PostgreSQL 18.4（`server_version_num = 180004`）参考重放与本地 PG 观察端在 Simple Q、Extended `PQexecParams`（文本/二进制）与 `PQprepare`/`PQdescribePrepared`/新 Bind `PQexecPrepared`（文本/二进制）上的 `command="SELECT 1"`、`cmd_tuples="1"`、`raw_hex="0000000a"` 及 `name="v"/oid=23/size=4/mod=-1/attribute=2` 完全一致，仅实例分配的 `table` OID 不同（local `1073742146` vs ref `16384`/`16390`）。

## 决策

- 2026-12-30 规划时决定复用原测试入口。复用第 1 项交接的证据格式与清理，独立重放本项输入。
- 2026-12-30 实施决策：严格按批次 2 并发隔离约定只修改本项独占文件 `pkg/server/testdata/pg20_coexist_04_mysql_rollback.py`、`docs/rust/pg20-coexist/4-mysql_rollback.md` 与本任务文件，不触碰 `pg20_coexist_common.py`、`pg_client_integration_test.rs` 或 `plan.md`。
- 2026-12-30 提交与状态决策：核查 `git status` 确认 `pkg/server/testdata/pg20_coexist_04_mysql_rollback.py` 与 `docs/rust/pg20-coexist/4-mysql_rollback.md` 均为开始前已存在的未跟踪文件（`??`），按 `plan.md`「不可将开始前的未跟踪脚本或共用文件整份误提交，无法分离时保留记录」不创建提交；同时本机缺少 PG 18.6（`180006`）参考构建导致 `full_diff_and_cleanup_unique = 0`。因此将任务保持为 `待回归` 并保留本文件，不误删卡。

## 实施与恢复

1. 已升级 `pkg/server/testdata/pg20_coexist_04_mysql_rollback.py`：
   - 对齐 `task_id = "pg20_04_mysql_rollback"`，全部断言通过 `h.check(...)` 累计；
   - 新增 PG Wire Describe 探测（`3.0`/`3.2`，`category="probe"`）、完整身份与对象映射核验（`capture_pg_session_context`、`capture_mysql_session_context`、`information_schema.tables`、有序初态与哨兵）；
   - 新增 MySQL 8.0.46 双独立连接参考回滚重放（`COM_QUERY` + `COM_STMT_PREPARE/EXECUTE`、状态位、同准备对象回滚后再读、`COM_STMT_CLOSE`、重连复核与 `DROP DATABASE` 消失核验）和 PG 18.4 观察协议参考重放及专用表消失核验；
   - 本地 3 协议模式（`default`/`3.0`/`3.2`）× 2 路径（`COM_QUERY`、`COM_STMT`）共 6 项唯一业务场景完整记录 5 阶段事件、写入者自读 12、PG A 新查询与准备语句新 Bind 文本/二进制读 10、回滚后同准备对象再读 10、关闭对象后重连与独立观察连接先核回滚结果再显式还原、以及逐项参考差分；
   - 末尾独立连接终检标记 `h.mark_cleanup_verified(business_case_ids)` 并记为 `category="cleanup"`。
2. 已更新 `docs/rust/pg20-coexist/4-mysql_rollback.md` 回填实际命令、槽位、退出码、测试数、唯一场景数、断言数、资源归零基线、缺口与脱敏证据索引。

## 验证与接受条件

从仓库根目录领取下述槽位后使用默认 features。首次观测、补断言后及局部修复后使用同一过滤器：

    env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_mysql_rollback -- --exact --nocapture --test-threads=1

验收结果：

- 语法检查（沙盒内）：`python3 -m py_compile pkg/server/testdata/pg20_coexist_04_mysql_rollback.py` 退出码 `0`。
- 槽位：`slot-1`；绝对路径 `CARGO_TARGET_DIR`：`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`（锁已释放）。
- 参考实例：隔离临时 `/tmp/pg20_ref_t04.XXXXXX` 内启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46，退出 `trap` 已关闭并删除临时目录，核查 `events.jsonl`/`summary.json`/`cleanup_report.json` 无 DSN/口令等敏感信息。
- 退出码：`0`（首次完整双端参考运行 `1.46s` 与同输入重复复验 `1.13s` 两次均退出码 `0`）。
- Rust 测试数：`1 passed; 0 failed; 0 ignored; 1366 filtered out`。
- 有效数：`passed/unique/raw_case_records = 9/9/9`（`duplicate_case_ids = []`），`business_unique = 6`，`local_passed_unique = 6`，`reference_replayed_unique = 6`（MySQL 8.0.46 + PG 18.4），`non_target_pg_diff_and_cleanup_unique = 6`，`full_diff_and_cleanup_unique = 0`，`stage_event_count = 32`（`events.jsonl` 共 41 行），`assertion_count = 1639`，`failed = false`，`cleanup_errors = []`。
- 资源与清理基线：停服前 `drain_deadline_ms = 5000` / `drain_elapsed_ms = 0` / `resource_counts = [0, 0, 1]` / `copy_out_active_sessions = 0` / `table_guards = 0` / `query_guards = 0`；停服后 `post_close_resource_counts = [0, 0, 0]`，`pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 均已删除并经 `information_schema.schemata` 验证消失。
- 脱敏证据目录：
  - 首次现状观测（补断言前）：`target/pg20-coexist-pg20_04_mysql_rollback-66732_57285_1-1798646268455`
  - 首次完整双端参考：`target/pg20-coexist-pg20_04_mysql_rollback-68058_57547_1-1798646436169`
  - 同输入重复复验：`target/pg20-coexist-pg20_04_mysql_rollback-68152_57589_1-1798646438106`

## 结果与回顾

- 任务 4 全部脚本断言、MySQL 8.0.46 双连接与 PG 18.4 真实参考重放、元数据差分、清理核验及证据文档均已落地并通过连续两次同输入实机复验，未修改任何共享文件，无生产代码缺陷。
- 缺口：`exact_pg18_6_reference (observed server_version_num=180004, target=180006)` 与 `CreateAnalyzeSession` 测试存储（RealTiKV 在范围外）。
- 提交状态：未提交（`pg20_coexist_04_mysql_rollback.py` 与 `4-mysql_rollback.md` 为开始前已存在的未跟踪文件，按 `plan.md` 不可整份误提交，已保留工作区记录并置任务状态为 `待回归`）。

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
