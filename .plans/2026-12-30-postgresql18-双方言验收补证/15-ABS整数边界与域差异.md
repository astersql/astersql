# 任务 15: ABS整数边界与域差异

先读并遵守[公共执行规则](plan.md)，按根 PLANS.md 维护本文件。

批次：【批次 3】 依赖：批次 2 的任务 13

状态：待回归

## 目的与来源

大计划 20 的原任务 15，对应[当前场景说明](../../docs/rust/pg20-coexist/15-abs_bounds.md)。int4取±2147483647；int8取±9223372036854775807及±9007199254740993，MySQL signed同输入准确取绝对值。PG int4最小值-2147483648须22003，而MySQL signed同值结果2147483648；分别比较绑定与显式CAST常量阶段，并在错误后双方合法ABS成功。

## 文件和接口

- 已注册测试为 `pkg/server/pg_client_integration_test.rs` 中的 `pg_client_integration_test::pg20_coexist_abs_bounds`。沿用现有模块和 run_pg20_coexist_probe。
- 测试脚本为 `pkg/server/testdata/pg20_coexist_15_abs_bounds.py`，证据写回 `docs/rust/pg20-coexist/15-abs_bounds.md`。本项独占脚本和说明。
- FUNC-ID-ABS。从 pkg/server/runtime.rs 的 ConcreteSessionDriver::open_ctx_with_dialect 追踪实际函数选择、类型和结果编码。复用 pkg/server/pg_query_test.rs、pkg/server/pg_types_test.rs 和 pkg/server/pg_extended_test.rs 中的对应断言。生产改动限实测证明缺失的局部接线，在本文件先记录失败、受影响调用和对应独立测试。

## 进度

- [x] (2026-12-30) 核对当前工作区（HEAD `08f434412c6e638fb60914344f44df5da19aabab`，本项脚本与说明均为开始前已存在的未跟踪文件 `??`）、参考构建（Homebrew PG 18.4 `180004` + MySQL `8.0.46` + libpq `180000`）和本项固定输入。
- [x] (2026-12-30) 记录改动前基线运行，补齐本项全部边界/精度/域差异/分阶段溢出/反序交错/NULL与零行描述/四端差分/独立清理断言（未修改 Rust 生产代码或共享文件）。
- [x] (2026-12-30) 同输入重复复验与关联 `pg_query_test::pg_function_01` 通过，核对清理、脱敏证据与提交范围；因缺失精确 PG `18.6`（`180006`）参考且目标脚本/说明为开始前未跟踪文件不可分离提交，保留本任务文件为 `待回归`。

## 发现

- 2026-12-30 静态核对：脚本兼有 int8 最小值交叉检查，与 16 的恢复链按相同输入去重。
- 2026-12-30 基线运行（`slot-2`，无参考）：旧脚本通过但暴露 `assertions=0`、`ref_replayed_unique=0`，probe/cleanup 混入 `business`，缺少 PG `int8` 绑定 `-2147483648` 对照、`pg_catalog.abs(CAST(...))` 写法、`M→P→M` 反序交错、NULL/零行描述保留与四端字段差分。
- 2026-12-30 真实参考差分发现（PG 18.4 + MySQL 8.0.46）：
  - PG 侧 7 项 `RowDescription` 字段与 PG 18.4 零差异（`exact_field_match = true`）；常量溢出经 `PQprepare`/`PQexecPrepared` 时两端均在 `Execute` 阶段报 `22003`（`execute_const_fold`）；RawPgWire 绑定溢出在 `Bind+Flush` 返回 `BindComplete`，`Execute+Sync` 仅返回 `[E(22003), Z('I')]`。
  - MySQL 侧全部 7 个合法边界值及 `MYSQL_TYPE_LONG` 绑定 `-2147483648` 的二进制行载荷与 MySQL 8.0.46 逐字节一致；透明记录三项实测协议差异：显示长度 `22` vs `21`、准备语句非空参数 `flags=129` + TiDB `Warning 1105 (skip prepared plan-cache: get a TableDual plan)` vs MySQL 8.0.46 `flags=128`/`warnings=0`、以及 `INT8_MIN` 溢出时 AsterSQL/TiDB 在 `ColumnDefinition41` 前报错（`column_count=0, row_count=0`）而 MySQL 8.0.46 先发 `ColumnDefinition41` 再在首行求值前报 `1690/22003`（`column_count=1, row_count=0`）。
  - 无需修改 Rust 生产代码，所有本地 PG/MySQL 边界与域语义已正确。

## 决策

- 2026-12-30 规划时决定复用原测试入口。复用第 13 项的 ABS 字段比较，本项只扩展自身输入与断言。
- 2026-12-30 在 `pg20_coexist_15_abs_bounds.py` 内新增局部辅助 `_assert_mysql_overflow_error`，不改动共享 `pg20_coexist_common.py`，如实兼容并记录 MySQL 8.0.46 `INT8_MIN` 溢出在 `ColumnDefinition41` 之后报错且 `rows == []` 的真实线协议行为。
- 2026-12-30 RawPgWire 溢出分阶段验证改用命名准备语句 `w_ovf` 并在循环后显式 `Close('S', 'w_ovf')`，避免中间 Simple 查询恢复按 PG 协议清空未命名语句。
- 2026-12-30 因 `pg20_coexist_15_abs_bounds.py` 与 `docs/rust/pg20-coexist/15-abs_bounds.md` 在任务开始前均为未跟踪文件（`??`），按 `plan.md` 公共提交规则不整份误提交，且本机仅具 PG `18.4`（`180004`）缺少目标 PG `18.6`（`180006`），保留工作区变更与本任务文件为 `待回归`。

## 实施与恢复

1. 对照现有脚本和说明冻结协议变体、参考输入和期望事件。先用下方命令检查现状，缺断言时在原脚本中补齐再运行。
2. 用十进制整数和网络字节序原始载荷对照，不经浮点转换。PG 分别以 int4 和 int8 绑定 -2147483648，跟 MySQL signed 分域比较，仅 int4 必须溢出。保留 2^53+1 两个符号和显式常量，逐端记录错误发生阶段。
3. 保留 PG→MySQL→PG 及反向交错、常量和适用的重新绑定。分别用各自固定构建校准本方言。PG int4/int8 结果核 23/4/−1、20/8/−1，MySQL signed 核类型 8 且无 unsigned。保留 NULL、错误和零行适用的描述。同一命令重复时使用新的证据目录和独立对象，按公共规则释放本轮资源，核查清理错误。

## 验证与接受条件

从仓库根目录领取下述槽位后使用默认 features。首次观测、补断言后及局部修复后使用同一过滤器。输入、断言和实现均未改变时无需重复运行。

    env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_bounds -- --exact --nocapture --test-threads=1

应能检出的运行期失败包括9007199254740993 被舍入、int4 被扩宽或 MySQL 错拒 2147483648。若已符合要求，保留当前通过证据。编译失败、准备失败和零测试分别记录。验收要求退出码 0、精确运行 1 个 Rust 测试且通过、无忽略，逐个核对本项预期场景与 events.jsonl、summary.json、清理记录。单独列出本地通过数、具备完整参考和清理证据的唯一场景数及缺口。仅本地通过不能据此声明完整验收。将脱敏证据索引交给大计划 21。

## 结果与回顾

- 代码基线与工作区：`HEAD = 08f434412c6e638fb60914344f44df5da19aabab`（`git_dirty = dirty`）；本项仅修改独占文件 `pkg/server/testdata/pg20_coexist_15_abs_bounds.py`、`docs/rust/pg20-coexist/15-abs_bounds.md` 与本任务文件，未触碰任何 Rust 生产或共享文件。
- 验证执行记录（全部领取 `slot-2`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-2`，结束后均已释放锁，临时参考目录均经 `trap` 清理）：
  1. 改动前基线（无参考）：`env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_bounds -- --exact --nocapture --test-threads=1` -> 退出码 `0`，`1 passed; 0 failed; 0 ignored`，证据 `target/pg20-coexist-pg20_15_abs_bounds-98159_61554_1-1798649393395/`。
  2. 补齐断言后首次完整四端运行（PG 18.4 `180004` + MySQL `8.0.46`）：同一命令 -> 退出码 `0`，`1 passed; 0 failed; 0 ignored`，`passed=14/unique=14/business_unique=9/local_passed_unique=9/reference_replayed_unique=9/non_target_pg_diff_and_cleanup_unique=9/full_diff_and_cleanup_unique=0/stage_event_count=12/assertion_count=7359/cleanup_errors=[]`，证据 `target/pg20-coexist-pg20_15_abs_bounds-1668_61991_1-1798649713125/`。
  3. 关联协议契约测试：`env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg_function_01 -- --exact --nocapture --test-threads=1` -> 退出码 `0`，`1 passed; 0 failed; 0 ignored`（耗时 `0.85s`）。
  4. 同输入重复复验（PG 18.4 `180004` + MySQL `8.0.46`）：同一命令 -> 退出码 `0`，`1 passed; 0 failed; 0 ignored`，`passed=14/unique=14/business_unique=9/local_passed_unique=9/reference_replayed_unique=9/non_target_pg_diff_and_cleanup_unique=9/full_diff_and_cleanup_unique=0/stage_event_count=12/assertion_count=7359/cleanup_errors=[]`，停服前 `drain_elapsed_ms=0`、`resource_counts=[0,0,0]`，停服后 `[0,0,0]`、双监听关闭、`D`/`E` 确认消失，证据 `target/pg20-coexist-pg20_15_abs_bounds-2737_62274_1-1798649806637/`。
- 首错与恢复：PG `int4` 绑定/常量 `-2147483648` 均首错 `22003`（零字段/零行），事务外与同语句重绑立即恢复，事务内 `BEGIN → E → 25P02` 期间 MySQL 仍可求得 `2147483648`、`ROLLBACK → I` 后 PG 恢复；MySQL `INT8_MIN` 首错 `1690/22003`（零行）并立即恢复。
- 未验证项与重跑条件：
  - 缺口 1：`exact_pg18_6_reference (observed server_version_num=180004, target=180006)`；提供 PostgreSQL `18.6`（`180006`）`PG18_REFERENCE_DSN` 后按同一命令重跑即可将 `full_diff_and_cleanup_unique` 从 `0` 推进至 `9`。
  - 缺口 2：RealTiKV 存储模式在范围外（当前使用默认 `CreateAnalyzeSession` 测试存储）。
- 提交结果：未创建 Git 提交（本项修改的脚本与说明均为开始前已存在的未跟踪文件 `??`，按 `plan.md` 公共规则不整份误提交，工作区变更与本任务文件保留为 `待回归`）。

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
