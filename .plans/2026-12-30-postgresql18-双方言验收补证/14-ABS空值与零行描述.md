# 任务 14: ABS空值与零行描述

先读并遵守[公共执行规则](plan.md)，按根 PLANS.md 维护本文件。

批次：【批次 3】 依赖：批次 2 的任务 13

状态：待回归

## 目的与来源

大计划 20 的原任务 14，对应[当前场景说明](../../docs/rust/pg20-coexist/14-abs_null.md)。同一定型ABS表达式绑定SQL NULL，返回一行NULL；加WHERE 1=0返回零行但描述完整。int4/int8、MySQL signed、text/binary及重新绑定非NULL均保留各自类型；不混淆NULL、空串、零行或缺证。

## 文件和接口

- 已注册测试为 `pkg/server/pg_client_integration_test.rs` 中的 `pg_client_integration_test::pg20_coexist_abs_null`。沿用现有模块和 run_pg20_coexist_probe。
- 测试脚本为 `pkg/server/testdata/pg20_coexist_14_abs_null.py`，证据写回 `docs/rust/pg20-coexist/14-abs_null.md`。本项独占脚本和说明。
- FUNC-ID-ABS。从 pkg/server/runtime.rs 的 ConcreteSessionDriver::open_ctx_with_dialect 追踪实际函数选择、类型和结果编码。复用 pkg/server/pg_query_test.rs、pkg/server/pg_types_test.rs 和 pkg/server/pg_extended_test.rs 中的对应断言。生产改动限实测证明缺失的局部接线，在本文件先记录失败、受影响调用和对应独立测试。

## 进度

- [x] (2026-12-30) 核对当前工作区（基线 SHA `08f434412c6e638fb60914344f44df5da19aabab`）、参考构建（libpq 18.0、本地 PG 18.4 `180004`、MySQL 8.0.46）和本项固定输入；确认 `pg20_coexist_14_abs_null.py` 与 `14-abs_null.md` 开始前均为未跟踪文件（`??`）。
- [x] (2026-12-30) 记录首次无参考基线运行，按任务 13 交接的 ABS 共用比较接口补齐本项完整断言（双写法、普通/准备描述/执行三阶段互比、同语句 `NULL -> -42 -> NULL` 重绑、PG `DataRow` 原始 `-1` 长度与 0 帧校验、MySQL `0xFB` 与二进制 `0x00 0x04` 空值位图校验、双向 `P->M->P`/`M->P->M` 交错、错误与跨入口恢复、四端差分及独立连接清理验证）；实测无生产 Rust 代码缺陷，未修改任何共享 Rust 或共用夹具文件。
- [x] (2026-12-30) 使用本地隔离 PG 18.4 + MySQL 8.0.46 参考完成首次全量差分与同输入重复复验，并行核验关联 `pg_query_test::pg_function_01`、清理报告、脱敏与证据回填；因缺少精确 PG 18.6（`180006`）参考且脚本/说明开始前未跟踪不可分离提交，保留任务文件并标为 `待回归`。

## 发现

2026-12-30 静态核对与基线观测：
- 改动前基线运行退出码 0，但暴露 `assertions = 0`、`stage_event_count = 0`、`ref_replayed_unique = 0`，probe/cleanup 混计入 `business_unique = 7`，且缺少反向交错 `M->P->M`、`pg_catalog.abs(CAST(...))` 对照、线级 PG `-1` 长度 / MySQL 二进制空值位图、错误恢复及四端差分。
- 实测本地 AsterSQL 与 PG 18.4（`180004`）：`int4`（`23/4/-1`）与 `int8`（`20/8/-1`）在未限定与 `pg_catalog.abs(CAST(...))`、Simple/`PQdescribePrepared`/`PQexecParams`/`PQexecPrepared`/RawPgWire（`3.0`/`3.2`）、NULL/`-42`/`WHERE 1=0` 全部 7 项字段描述与 PG 18.4 严格一致（`metadata_deltas = {}`）；RawPgWire 同语句 `NULL -> -42 -> NULL` 实测 `DataRow` 载荷为 `0001ffffffff -> 0001000000023432(text) / 0001000000040000002a(int4 bin) -> 0001ffffffff`，`WHERE 1=0` 为 0 个 `DataRow` 帧且 `CommandComplete = SELECT 0`。
- 实测本地 AsterSQL 与 MySQL 8.0.46：线级 NULL 字节逐字节一致（text `0xfb` vs `-42` `0x023432`、binary `0x0004 -> 0x00002a00000000000000 -> 0x0004`、`WHERE 1=0` 为 0 行包）；`ColumnDefinition41` 核心字段与 `flags`（可空/准备为 `128`，非空常量 `-42` 为 `129`）完全一致；仅如实存在 `length`（AsterSQL `22` vs MySQL 8 `21`）与 `COM_STMT_EXECUTE` 的 1 条 TiDB `Warning 1105: skip prepared plan-cache: get a TableDual plan` 差异，已在 `events.jsonl` 与 `14-abs_null.md` 透明记录。
- 无生产 Rust 缺陷需要修改，满足零生产接线修改即可完整通过本地与双端参考断言。

## 决策

- 2026-12-30 规划时决定复用原测试入口。复用第 13 项的 ABS 字段比较，本项只扩展自身输入与断言。
- 2026-12-30 实施决策：严格遵守并发写入隔离，不修改 `pg20_coexist_common.py`、`pg_client_integration_test.rs` 与 `plan.md`；在 `pg20_coexist_14_abs_null.py` 内部新增局部辅助函数验证 MySQL 线级 `0xFB` 与二进制 `0x00 0x04` 空值位图及 PG `DataRow` 原始 `-1` 载荷。
- 2026-12-30 收尾决策：因本机仅有 PG 18.4（`180004`）而缺目标 PG 18.6（`180006`）参考实例（`full_diff_and_cleanup_unique = 0`），且 `pg20_coexist_14_abs_null.py` 与 `14-abs_null.md` 在本任务开始前即处于未跟踪（`??`）状态不可分离提交，按 `plan.md` 保留工作区变更与本任务文件，标记为 `待回归`。

## 实施与恢复

1. 对照现有脚本和说明冻结协议变体、参考输入和期望事件。先用下方命令检查现状，缺断言时在原脚本中补齐再运行。
2. 在同一语句上按 NULL、-42、NULL 重绑。对照 PG DataRow 的 -1 长度、无 DataRow 和 MySQL 空值位图。分别比较普通查询、准备描述和实际执行的完整列定义，保存零行和非空 42 的对照。
3. 保留 PG→MySQL→PG 及反向交错、常量和适用的重新绑定。分别用各自固定构建校准本方言。PG int4/int8 结果核 23/4/−1、20/8/−1，MySQL signed 核类型 8 且无 unsigned。保留 NULL、错误和零行适用的描述。同一命令重复时使用新的证据目录和独立对象，按公共规则释放本轮资源，核查清理错误。

## 验证与接受条件

从仓库根目录领取下述槽位后使用默认 features。首次观测、补断言后及局部修复后使用同一过滤器。输入、断言和实现均未改变时无需重复运行。

    env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_null -- --exact --nocapture --test-threads=1

应能检出的运行期失败包括NULL 变为空串、空值行被丢弃、零行描述消失或下一次仍读旧值。若已符合要求，保留当前通过证据。编译失败、准备失败和零测试分别记录。验收要求退出码 0、精确运行 1 个 Rust 测试且通过、无忽略，逐个核对本项预期场景与 events.jsonl、summary.json、清理记录。单独列出本地通过数、具备完整参考和清理证据的唯一场景数及缺口。仅本地通过不能据此声明完整验收。将脱敏证据索引交给大计划 21。

## 结果与回顾

执行基线：`08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`），`PG_LIBPQ_LIBRARY=/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq_version = 180000`），参考端为隔离 `/tmp/pg20_ref_t14.*` 启停的 PG 18.4（`server_version_num = 180004`）与 MySQL 8.0.46（测试后已停服并删目录）。

验证命令与实测结果：
- 基线观测（无参考，槽位 `slot-1`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`）：
  `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_null -- --exact --nocapture --test-threads=1`
  退出码 `0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`；证据 `target/pg20-coexist-pg20_14_abs_null-93195_60904_1-1798648833510/`（旧脚本 `assertions=0`, `ref_replayed_unique=0`）。
- 首次完整双端参考运行（PG 18.4 + MySQL 8.0.46，槽位 `slot-1`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`）：
  `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_null -- --exact --nocapture --test-threads=1`
  退出码 `0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（测试耗时 `1.76s`）；证据 `target/pg20-coexist-pg20_14_abs_null-95238_61117_1-1798649071140/`。
- 关联协议契约测试（槽位 `slot-2`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-2`）：
  `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg_function_01 -- --exact --nocapture --test-threads=1`
  退出码 `0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（耗时 `0.63s`）。
- 同输入重复复验运行（PG 18.4 + MySQL 8.0.46，槽位 `slot-2`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-2`）：
  `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_null -- --exact --nocapture --test-threads=1`
  退出码 `0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（测试耗时 `1.34s`）；证据 `target/pg20-coexist-pg20_14_abs_null-95991_61288_1-1798649136577/`。

有效计数、恢复与资源基线（两次完整运行完全一致）：
- `passed = 14`, `unique = 14`, `raw_case_records = 14`, `duplicate_case_ids = []`（9 business + 4 probe + 1 cleanup），`stage_event_count = 12`, `assertion_count = 11434`。
- `business_unique = 9`，`local_passed_unique = 9`，`reference_replayed_unique = 9`（PG 18.4 + MySQL 8.0.46），`non_target_pg_diff_and_cleanup_unique = 9`，`full_diff_and_cleanup_unique = 0`（缺少精确 PG 18.6 `180006`）。
- 首错与恢复：PG `SELECT abs() AS v` 与 `SELECT abs(NULL::text) AS v` 返回 `42883`、无 `RowDescription`/`DataRow`、`tx_status = I`；MySQL `SELECT ABS() AS v` 返回 `1582 / 42000`、无 columns/rows；原连接与另一入口立即恢复合法 `NULL` / `-42` / `WHERE 1=0`。
- 资源与清理：`cleanup_errors = []`，停服前 `drain_deadline_ms = 5000`、`drain_elapsed_ms = 0`、`running_workers = 0`、`open_contexts = 0`、`active_executing_queries = 0`、`copy_out_active_sessions = 0`、`table/query_guards = 0/0`、`resource_counts = [0, 0, 2]`；停服后 `post_close_resource_counts = [0, 0, 0]`、`pg_listener_closed = true`、`mysql_listener_closed = true`，`D`/`E` 删除并经 `information_schema.schemata` 确认消失。

未验证项与重跑条件：
- `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：待提供 PostgreSQL `18.6`（`server_version_num = 180006`）参考实例后，设置 `PG18_REFERENCE_DSN` 与 `MYSQL8_REFERENCE_*` 使用同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 9`。
- `CreateAnalyzeSession` 测试存储不替代 RealTiKV（范围外）。

提交状态：
- 未创建 Git 提交：`pkg/server/testdata/pg20_coexist_14_abs_null.py` 与 `docs/rust/pg20-coexist/14-abs_null.md` 在本任务开始前均为未跟踪文件（`??`），按 `plan.md` 规定不可将开始前已存在的未跟踪脚本或说明整份误提交；变更保留于工作区并完整记录于本任务文件与 `docs/rust/pg20-coexist/14-abs_null.md`。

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
