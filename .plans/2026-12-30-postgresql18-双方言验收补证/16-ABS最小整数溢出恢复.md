# 任务 16: ABS最小整数溢出恢复

先读并遵守[公共执行规则](plan.md)，按根 PLANS.md 维护本文件。

批次：【批次 3】 依赖：批次 2 的任务 13

状态：待回归

## 目的与来源

大计划 20 的原任务 16，对应[当前场景说明](../../docs/rust/pg20-coexist/16-abs_overflow.md)。PG int8最小值-9223372036854775808与MySQL signed同值分别按自身溢出契约拒绝，PG目标22003；采常量折叠与参数执行的实际错误阶段。自动提交及显式事务的恢复按各自状态，适用Sync/ROLLBACK后重试合法ABS；另一入口在出错期间仍得到正确值。

## 文件和接口

- 已注册测试为 `pkg/server/pg_client_integration_test.rs` 中的 `pg_client_integration_test::pg20_coexist_abs_overflow`。沿用现有模块和 run_pg20_coexist_probe。
- 测试脚本为 `pkg/server/testdata/pg20_coexist_16_abs_overflow.py`，证据写回 `docs/rust/pg20-coexist/16-abs_overflow.md`。本项独占脚本和说明。
- FUNC-ID-ABS。从 pkg/server/runtime.rs 的 ConcreteSessionDriver::open_ctx_with_dialect 追踪实际函数选择、类型和结果编码。复用 pkg/server/pg_query_test.rs、pkg/server/pg_types_test.rs 和 pkg/server/pg_extended_test.rs 中的对应断言。生产改动限实测证明缺失的局部接线，在本文件先记录失败、受影响调用和对应独立测试。

## 进度

- [x] (2026-12-30) 核对当前工作区（HEAD `08f434412c6e638fb60914344f44df5da19aabab`，`pg20_coexist_16_abs_overflow.py` 与 `16-abs_overflow.md` 为任务前已存在未跟踪文件）、参考构建（本机 PG 18.4 `180004` + MySQL 8.0.46 + libpq `180000`）和本项固定输入。
- [x] (2026-12-30) 记录首次改动前基线运行，补齐 `CoexistHarness.check`、任务 13 共用 ABS 描述比较、PG/MySQL 四端真实参考重放、RawPgWire 3.0/3.2 分步错误阶段探测（`Parse`/`Describe`/`Bind`/`Execute`）与独立清理校验；无需生产 Rust 改动。
- [x] (2026-12-30) 同输入复验（PG 18.4 + MySQL 8.0.46）及 `pg_query_test::pg_function_01` 全部通过，核清理与脱敏合规；因缺少精确 PG 18.6（`180006`）参考且脚本/说明为任务前未跟踪文件不可分离提交，保留本任务文件并标记为 `待回归`。

## 发现

2026-12-30 静态核对。_collect_reference_probes 含常量错误对照，须补参数及显式事务错误后的真实状态对照。尚无本轮运行结论。

2026-12-30 实测发现：
- 基线旧脚本运行 `assertions=0`、`ref_replayed_unique=0`，未调用 `CoexistHarness.check` 与任务 13 ABS 共用接口，且将 snapshot/cleanup 混记为 `business`，未校验 MySQL `UNSIGNED` 标志与 `SHOW WARNINGS`。
- PG 常量折叠与参数执行（文本/二进制）在 AsterSQL 与 PG 18.4（`180004`）上均于 `execute` 阶段首次报 `22003`（`Parse` 与 `Describe('S')` 均成功返回 `20/8/-1`；`RawPgWire` `3.0`/`3.2` 观测到 `BindComplete('2')` 先于 `ErrorResponse('E')` 且无 `T`/`D` 帧）；显式 `BEGIN` 溢出后 `Sync` 维持 `E`、后续语句报 `25P02`、`ROLLBACK` 回 `I` 并重绑 `-7` 得 `7`。
- MySQL 8.0.46 在 `COM_QUERY` 与 `COM_STMT_EXECUTE` 最小 signed 溢出时先发送 1 列 `ColumnDefinition41` 再在行求值阶段发 `ERR 1690/22003`（`rows=[]`）且 `SHOW WARNINGS` 返回 `1690`；AsterSQL 在发送列定义前即返回 `ERR 1690/22003`（`columns=[]`, `rows=[]`）且 `SHOW WARNINGS` 返回 `[]`。两端均发射 0 数据行、显式 `BEGIN` 下保持 `SERVER_STATUS_IN_TRANS (0x0001)` 并在 `ROLLBACK` 后恢复。该差异已在 `events.jsonl` 与 `docs/rust/pg20-coexist/16-abs_overflow.md` 透明记录，未伪报相等。
- 无生产 Rust bug，不需要修改共享 Rust 文件。

## 决策

2026-12-30 规划时决定复用原测试入口。复用第 13 项的 ABS 字段比较，本项只扩展自身输入与断言。

2026-12-30 执行决策：
- 在 `pg20_coexist_16_abs_overflow.py` 中新增局部辅助 `_assert_mysql_overflow_error`，不改动并发共享的 `pg20_coexist_common.py`，既对 AsterSQL 走 `abs_assert_mysql_error_no_result`，又对 MySQL 8.0.46 行求值期前置 `ColumnDefinition41` 执行完整 `abs_assert_mysql_column` 校验并记录 `error_wire_phase`。
- `RawPgWire` `3.0`/`3.2` 使用 `[Parse, Sync]` → `[Describe('S'), Sync]` → `[Bind, Execute, Sync]`，以 `BindComplete('2')` 是否先于 `ErrorResponse('E')` 精确判定 `Bind` vs `Execute` 首错阶段，避免自动提交 `Sync` 提前关闭未命名 portal。
- 因本机缺失精确 PG 18.6（`180006`，实测为 PG 18.4 `180004`）参考，且 `pkg/server/testdata/pg20_coexist_16_abs_overflow.py` 与 `docs/rust/pg20-coexist/16-abs_overflow.md` 为任务前已存在未跟踪文件不可分离提交，按 `plan.md` 与交接约定保留工作区改动、不误提交整份未跟踪文件、保留本任务文件并标为 `待回归`。

## 实施与恢复

1. 对照现有脚本和说明冻结协议变体、参考输入和期望事件。先用下方命令检查现状，缺断言时在原脚本中补齐再运行。
2. 常量、文本和二进制绑定最小 int8，分别记录 Parse、Bind 与 Execute 的实际首错。核 MySQL 参考 1690/22003 和警告，PG 显式事务 E、25P02、Sync 后仍 E、回滚回 I。对端穿插 -7 得 7，原连接恢复后重绑 -7。
3. 保留 PG→MySQL→PG 及反向交错、常量和适用的重新绑定。分别用各自固定构建校准本方言。PG int4/int8 结果核 23/4/−1、20/8/−1，MySQL signed 核类型 8 且无 unsigned。保留 NULL、错误和零行适用的描述。同一命令重复时使用新的证据目录和独立对象，按公共规则释放本轮资源，核查清理错误。

## 验证与接受条件

从仓库根目录领取下述槽位后使用默认 features。首次观测、补断言后及局部修复后使用同一过滤器。输入、断言和实现均未改变时无需重复运行。

    env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_overflow -- --exact --nocapture --test-threads=1

应能检出的运行期失败包括最小值绕回、报错阶段错配、原连接无法恢复或对端被污染。若已符合要求，保留当前通过证据。编译失败、准备失败和零测试分别记录。验收要求退出码 0、精确运行 1 个 Rust 测试且通过、无忽略，逐个核对本项预期场景与 events.jsonl、summary.json、清理记录。单独列出本地通过数、具备完整参考和清理证据的唯一场景数及缺口。仅本地通过不能据此声明完整验收。将脱敏证据索引交给大计划 21。

## 结果与回顾

2026-12-30 执行完成（状态：`待回归`）：

- **修改文件清单**（仅本项独占文件，未触碰 `pg20_coexist_common.py`、`pg_client_integration_test.rs`、`pkg/session/runtime/*` 或 `plan.md`）：
  - `pkg/server/testdata/pg20_coexist_16_abs_overflow.py`
  - `docs/rust/pg20-coexist/16-abs_overflow.md`
  - `.plans/2026-12-30-postgresql18-双方言验收补证/16-ABS最小整数溢出恢复.md`
- **验证命令、槽位与结果**（基线 SHA `08f434412c6e638fb60914344f44df5da19aabab`，`PG_LIBPQ_LIBRARY=/opt/homebrew/opt/libpq/lib/libpq.5.dylib`，槽位 `slot-1`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`）：
  1. 改动前基线观测（无参考）：`env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_overflow -- --exact --nocapture --test-threads=1` → 退出码 `0`，`1 passed`，`assertions=0`，`ref_replayed_unique=0`，证据目录 `target/pg20-coexist-pg20_16_abs_overflow-98273_61605_1-1798649410041/`。
  2. 补齐断言后首次完整运行（临时隔离 PG 18.4 `180004` + MySQL 8.0.46）：同命令 → 退出码 `0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（`1.42s`），`passed/unique=13/13`，`business_unique=9`，`local_passed_unique=9`，`reference_replayed_unique=9`，`non_target_pg_diff_and_cleanup_unique=9`，`full_diff_and_cleanup_unique=0`，`stage_event_count=15`，`assertion_count=6162`，`cleanup_errors=[]`，停服前归零 `1ms`（`resource_counts=[0,0,0]`），停服后 `[0,0,0]` 且双监听关闭、库已删空；证据目录 `target/pg20-coexist-pg20_16_abs_overflow-2067_62070_1-1798649770399/`。
  3. 关联协议契约测试：`env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg_function_01 -- --exact --nocapture --test-threads=1` → 退出码 `0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（`0.82s`）。
  4. 同输入重复复验（新临时隔离 PG 18.4 `180004` + MySQL 8.0.46）：`pg20_coexist_abs_overflow` → 退出码 `0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（`1.14s`），有效计数与断言数同上（`business_unique=9`, `assertion_count=6162`, `cleanup_errors=[]`），新证据目录 `target/pg20-coexist-pg20_16_abs_overflow-2876_62326_1-1798649820068/`，脱敏检查 0 泄漏，`/tmp/pg20_ref_t16.*` 已清理无残留。
- **未验证/重跑条件与提交状态**：
  - 缺口：`exact_pg18_6_reference (observed server_version_num=180004, target=180006)`；具备 PG `18.6`（`180006`）参考后使用上述同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 9`。
  - 未提交：本次修改的两个文件在任务前均为未跟踪文件（`??`），按 `plan.md` 不整份误提交，当前保留工作区改动待统一收尾处理。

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
