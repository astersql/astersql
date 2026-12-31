# 任务 17: ABS参数数目错误隔离

先读并遵守[公共执行规则](plan.md)，按根 PLANS.md 维护本文件。

批次：【批次 3】 依赖：批次 2 的任务 13

状态：待回归

## 目的与来源

大计划 20 的原任务 17，对应[当前场景说明](../../docs/rust/pg20-coexist/17-abs_arity.md)。PG abs()及MySQL ABS()采用各自合法语法，PG42883、MySQL按参考参数数目错误；无成功行或成功描述，错误后原连接合法ABS成功，另一入口值和类型不变。显式记录分析/Prepare/执行阶段，不能把缺工厂或网络错误当预期。

## 文件和接口

- 已注册测试为 `pkg/server/pg_client_integration_test.rs` 中的 `pg_client_integration_test::pg20_coexist_abs_arity`。沿用现有模块和 run_pg20_coexist_probe。
- 测试脚本为 `pkg/server/testdata/pg20_coexist_17_abs_arity.py`，证据写回 `docs/rust/pg20-coexist/17-abs_arity.md`。本项独占脚本和说明。
- FUNC-ID-ABS。从 pkg/server/runtime.rs 的 ConcreteSessionDriver::open_ctx_with_dialect 追踪实际函数选择、类型和结果编码。复用 pkg/server/pg_query_test.rs、pkg/server/pg_types_test.rs 和 pkg/server/pg_extended_test.rs 中的对应断言。生产改动限实测证明缺失的局部接线，在本文件先记录失败、受影响调用和对应独立测试。

## 进度

- [x] (2026-12-30) 核对当前工作区（HEAD `08f434412c6e638fb60914344f44df5da19aabab`）、`ConcreteSessionDriver::open_ctx_with_dialect`、`signed_abs_protocol_contract`、本机参考构建（PG 18.4 `180004` + MySQL 8.0.46）及本项固定输入；记录改动前基线观测。
- [x] (2026-12-30) 实测校准 PG 18.4 与 MySQL 8.0.46 真实拒绝阶段（锁死 PG `simple_analyze` / `extended_parse_analyze` 与 MySQL `com_query` / `com_stmt_prepare`），补齐任务 17 脚本的四端差分、反假阳性对照、失败前后 `-7 -> 7` 及预存准备语句 `(-7, NULL, -7)` 重绑、零行描述、RawPgWire `3.0`/`3.2` 严格 `[E, Z]` 帧序与独立清理验证；未发现生产代码缺陷，无需改动 Rust 源码。
- [x] (2026-12-30) 同输入首次运行与重复复验全部通过，关联 `pg_query_test::pg_function_01` 与 `pg_query_test::pg_function_01_mysql` 通过，脱敏证据与说明已回填；因缺少精确 PG 18.6 (`180006`) 参考实例且独占脚本/说明均为开始前已存在未跟踪文件不可分离提交，保留工作区记录并将状态置为 `待回归`。

## 发现

- 2026-12-30 静态核对与基线观测（证据目录 `target/pg20-coexist-pg20_17_abs_arity-98719_61696_1-1798649467061/`）：旧脚本使用裸 `assert` 导致 `assertion_count = 0`、把 probe/cleanup/ref 混入 `business` 计数、`ref_replayed_unique = 0`，且 `_mysql_prepared_expect_arity_err` 宽松允许 Prepare 或 Execute 任一阶段拒绝，未覆盖失败前 `-7` 基线、预存语句重绑、`RawPgWire 3.0` 与显式事务内 `25P02` 校验。
- 2026-12-30 真实参考阶段校准：在隔离临时 MySQL 8.0.46 实例上实测 `SELECT ABS() AS v`、`SELECT ABS(1, 2) AS v`、`SELECT ABS(?, ?) AS v`、`SELECT ABS(CAST(? AS SIGNED), CAST(? AS SIGNED)) AS v`，`COM_STMT_PREPARE` 全部严格在 `com_stmt_prepare` 阶段返回 `1582 / 42000`（绝不推迟到 `COM_STMT_EXECUTE`）；在 PG 18.4（`180004`）上 6 条零参/双参/参数化双参 SQL 在 Simple、`PQprepare` 与 `PQexecParams` 全部在 `simple_analyze` / `extended_parse_analyze` 返回 `42883` 且无结果列/行。
- 2026-12-30 四端实测结果：AsterSQL 本地 PG 侧 6 条非法参数数目 SQL 的拒绝阶段、SQLSTATE `42883`、错误消息文本、显式事务 `T -> E (42883) -> 25P02 -> ROLLBACK -> I`、`RawPgWire 3.0/3.2` 严格 `[E, Z]` 帧序及恢复后 `int4` (`23/4/-1`) / `int8` (`20/8/-1`) 7 项列定义全部与 PG 18.4 逐字节完全一致。MySQL 侧 `COM_QUERY` 与 `COM_STMT_PREPARE` 阶段、`1582/42000`、零列/零行及恢复后 `BIGINT`（`type_code=8`, 有符号, `charset=63`, `decimals=0`）全部一致；如实记录 3 项已知 AsterSQL/TiDB vs MySQL 8.0.46 差异：错误消息前缀与大小写（`[expression:1582]... 'abs'` vs `... 'ABS'`）、显示长度 `22` vs `21`、准备语句 `COM_STMT_EXECUTE` 的 TiDB `Warning 1105: skip prepared plan-cache: get a TableDual plan`。
- 2026-12-30 环境限制：`rustcodegraph` 在沙盒内报 `operation not permitted`，按约定回退 `rg` 与文件读取；测试需连接 `127.0.0.1` 回环端口，仅对测试运行命令使用 `BypassSandbox: true`。本机仅有 PG 18.4（`180004`），无目标 PG 18.6（`180006`）。

## 决策

- 2026-12-30 规划时决定复用原测试入口。复用第 13 项的 ABS 字段比较，本项只扩展自身输入与断言。
- 2026-12-30 执行时决定严格锁死 MySQL 准备路径必须在 `com_stmt_prepare` 阶段报错（若 `COM_STMT_PREPARE` 意外成功则关闭句柄并直接判失败），PG 扩展路径必须在 `extended_parse_analyze` 阶段报错，与真实参考端对齐并杜绝延迟报错或假阳性。
- 2026-12-30 决定不修改任何共享文件（`pg20_coexist_common.py`、`pg_client_integration_test.rs`、`pkg/session/runtime/*`），因为 AsterSQL 本地行为已全部通过 21,850 条断言与四端差分；仅更新独占的 `pkg/server/testdata/pg20_coexist_17_abs_arity.py`、`docs/rust/pg20-coexist/17-abs_arity.md` 与本任务文件。
- 2026-12-30 提交与状态决策：按 `plan.md` 与本批次交接约束，`pkg/server/testdata/pg20_coexist_17_abs_arity.py` 与 `docs/rust/pg20-coexist/17-abs_arity.md` 在开始前即为未跟踪文件（`??`），不可整份误提交，且本机缺失精确 PG 18.6（`180006`）参考实例（`full_diff_and_cleanup_unique = 0`），因此保留工作区修改与本任务文件，标记为 `待回归`。

## 实施与恢复

1. 对照现有脚本和说明冻结协议变体、参考输入和期望事件。先用下方命令检查现状，缺断言时在原脚本中补齐再运行。
2. 保留两端普通与准备路径，比较 MySQL 1582/42000、PG 42883 与首错的精确阶段，排除网络、解析和缺工厂假阳性。失败前后重复单参 -7 核 7 和本方言列定义，核错误期间对端成功。
3. 保留 PG→MySQL→PG 及反向交错、常量和适用的重新绑定。分别用各自固定构建校准本方言。PG int4/int8 结果核 23/4/−1、20/8/−1，MySQL signed 核类型 8 且无 unsigned。保留 NULL、错误和零行适用的描述。同一命令重复时使用新的证据目录和独立对象，按公共规则释放本轮资源，核查清理错误。

## 验证与接受条件

从仓库根目录领取下述槽位后使用默认 features。首次观测、补断言后及局部修复后使用同一过滤器。输入、断言和实现均未改变时无需重复运行。

    env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_arity -- --exact --nocapture --test-threads=1

应能检出的运行期失败包括错误仅因缺失函数、非法调用返回数据或后续合法签名被污染。若已符合要求，保留当前通过证据。编译失败、准备失败和零测试分别记录。验收要求退出码 0、精确运行 1 个 Rust 测试且通过、无忽略，逐个核对本项预期场景与 events.jsonl、summary.json、清理记录。单独列出本地通过数、具备完整参考和清理证据的唯一场景数及缺口。仅本地通过不能据此声明完整验收。将脱敏证据索引交给大计划 21。

## 结果与回顾

- 代码基线：`08f434412c6e638fb60914344f44df5da19aabab`（`dirty`），`PG_LIBPQ_LIBRARY=/opt/homebrew/opt/libpq/lib/libpq.5.dylib`（`libpq 180000`）。
- 验证运行记录（均领取 Cargo 共享槽位 `slot-1`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`，退出释放锁）：
  1. 改动前基线观测（无参考）：退出码 `0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（`0.73s`），证据 `target/pg20-coexist-pg20_17_abs_arity-98719_61696_1-1798649467061/`。
  2. 补断言后首次完整运行（PG 18.4 `180004` + MySQL 8.0.46）：退出码 `0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（`2.22s`），证据 `target/pg20-coexist-pg20_17_abs_arity-919_61907_1-1798649679980/`。
     - `passed=19`, `unique=19`, `raw_case_records=19`, `duplicate_case_ids=[]`（15 业务 + 3 探测 + 1 清理）
     - `business_unique=15`, `local_passed_unique=15`, `reference_replayed_unique=15`, `non_target_pg_diff_and_cleanup_unique=15`, `full_diff_and_cleanup_unique=0`
     - `stage_event_count=3`, `assertion_count=21850`, `cleanup_errors=[]`, `failed=false`
     - 停服前资源基线期限 `5000ms` / 实测 `0ms`（`running_workers=0, open_contexts=0, active_executing_queries=0, resource_counts=[0,0,1]`）；停服后 `post_close_resource_counts=[0,0,0]`，双监听已关闭，`D`/`E` 删除并查 `information_schema.schemata` 确认消失。
  3. 关联协议契约测试：
     - `pg_query_test::pg_function_01`：退出码 `0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（`0.61s`）
     - `pg_query_test::pg_function_01_mysql`：退出码 `0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（`0.57s`）
  4. 同输入重复复验（新临时 PG 18.4 + MySQL 8.0.46）：退出码 `0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（`2.48s`），证据 `target/pg20-coexist-pg20_17_abs_arity-2210_62097_1-1798649784808/`，结果与首次运行完全一致（`15/15/15/15/0`, `21850` 断言, `0` 清理错误, 脱敏检查通过）。
- 未验证项 / 缺口：
  1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：待提供 PG 18.6 (`180006`) 参考实例重跑以闭合 `full_diff_and_cleanup_unique = 15`。
  2. 默认存储模式为 `CreateAnalyzeSession` 测试存储，不含 RealTiKV（范围外）。
- 提交结果：未执行 `git commit`。本任务独占修改的 `pkg/server/testdata/pg20_coexist_17_abs_arity.py` 与 `docs/rust/pg20-coexist/17-abs_arity.md` 在任务开始前即为工作区未跟踪文件（`??`），遵守 `plan.md`“不可将开始前的未跟踪脚本或共用文件整份误提交，无法分离时保留记录”的约束；且缺失 PG 18.6 精确参考实例，故保留工作区变更与任务文件并置为 `待回归`。重跑条件：配置 `PG18_REFERENCE_DSN` 指向 PostgreSQL `18.6`（`180006`）与 `MYSQL8_REFERENCE_HOST/PORT` 指向 MySQL 8 后执行同一 `cargo test` 命令即可。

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
