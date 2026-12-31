# 任务 21: VERSION构建身份缓存隔离

先读并遵守[公共执行规则](plan.md)，按根 PLANS.md 维护本文件。

批次：【批次 2】 依赖：批次 1 的任务 1

状态：待回归

## 目的与来源

大计划 20 的原任务 21，对应[当前场景说明](../../docs/rust/pg20-coexist/21-version.md)。两入口VERSION()交错普通/准备执行和重复缓存使用，PG/MySQL各自显示真实产品构建来源及自身类型；关联同服务SHA与握手身份，禁止相互覆盖或冒充参考PG版本。与参考比较语义和格式契约，不要求构建串逐字相等；设置/数据无副作用及清理必须有证据。

## 文件和接口

- 已注册测试为 `pkg/server/pg_client_integration_test.rs` 中的 `pg_client_integration_test::pg20_coexist_version`。沿用现有模块和 run_pg20_coexist_probe。
- 新增独立回归单测为 `pkg/server/pg_query_test.rs` 中的 `pg_query_test::pg20_21_mysql_version_arity_1582`。
- 测试脚本为 `pkg/server/testdata/pg20_coexist_21_version.py`，证据写回 `docs/rust/pg20-coexist/21-version.md`。本项独占脚本和说明。
- FUNC-SYS-IDENTITY。从 pkg/server/runtime.rs 的 ConcreteSessionDriver::open_ctx_with_dialect 追踪实际函数选择、类型和结果编码。复用 pkg/server/pg_query_test.rs、pkg/server/pg_types_test.rs 和 pkg/server/pg_extended_test.rs 中的对应断言。生产改动限实测证明缺失的局部接线，在本文件先记录失败、受影响调用和对应独立测试。

## 进度

- [x] (2026-12-30) 核对当前工作区（基线 SHA `08f434412c6e638fb60914344f44df5da19aabab`，`git_dirty = dirty`）、参考构建（隔离 PG 18.4 `server_version_num=180004` + MySQL 8.0.46）和本项固定输入。
- [x] (2026-12-30) 记录首次基线与补断言后双端参考实测，补齐 `pkg/server/testdata/pg20_coexist_21_version.py` 全部断言，定位并复现 MySQL `SELECT VERSION(1) AS v` 返回 `1105/HY000` 而非 `1582/42000` 的生产缺陷。
- [x] (2026-12-30) 在串行窗口实施最小生产修复（`pkg/session/runtime/planning.rs:3651` 补 `| "version"`）与独立回归单测（`pkg/server/pg_query_test.rs::pg20_21_mysql_version_arity_1582`），仅对修改的 Rust 文件执行 `rustfmt --edition 2024 --config skip_children=true`，回归单测与连续两轮同输入双端参考（PG 18.4 + MySQL 8.0.46）`pg20_coexist_version` 均通过；因缺失精确 PG 18.6 (`180006`) 参考且既有未跟踪/混脏文件不可分离提交，保留任务文件为 `待回归`。

## 发现

- 2026-12-30 静态核对。`PG20_EXPECTED_PG_VERSION`（`astersql_expression::pg_version()`）与 `PG20_EXPECTED_MYSQL_VERSION`（`astersql_parser_mysql::r#const::ServerVersion()`）由 Rust 探针传入，启动参数（PG `server_version = "18.0 (AsterSQL)"` / `180000`）、握手（MySQL `8.0.11-TiDB-v8.4.0-this-is-a-placeholder`）与 SQL 输出已分别保存；`pkg/session/plan_cache_runtime.rs::dialect_plan_cache_key` 按 `mysql:` / `postgresql:` 隔离共享计划缓存键。
- 2026-12-30 首次基线与补断言实测缺陷复现（`target/pg20-coexist-pg20_21_version-92861_60859_1-1798648776197/` 与 `target/pg20-coexist-pg20_21_version-96474_61311_1-1798649150909/`）：
  - 沙盒内连接 `127.0.0.1` 触碰 `PermissionError: [Errno 1] Operation not permitted`（仅测试运行使用沙盒外执行）。
  - 生产缺陷与受影响调用：MySQL `COM_QUERY` / `COM_STMT_PREPARE` → `pkg/session/runtime/planning.rs:3644-3653`（`validate_function_visibility` 中 MySQL 预执行 arity 校验白名单列出 `"abs" | "ifnull" | "date_format" | "json_extract" | "soundex" | "tidb_version"`，独漏 `"version"`）→ 跳过 `ClassExpression.NewStd(ErrWrongParamcountToNativeFct)` → 落入 `pkg/session/runtime/relational_value.rs:2725-2726`（`VerifyArgsWrapper("version", Args.len()).map_err(|error| session_error("validate native VERSION", error))`）→ 丢失 `[expression:1582]` 标识 → `pkg/server/conn.rs:272` 兜底映射为 `(1105, b"HY000")`。
  - 参考端对照与 Go 行为依据：Go `pkg/expression/errors.go:28` 定义 `ErrIncorrectParameterCount = dbterror.ClassExpression.NewStd(mysql.ErrWrongParamcountToNativeFct)`（1582 / 42000）；隔离 MySQL 8.0.46 参考端实测对 `SELECT VERSION(1) AS v`、`SELECT VERSION(NULL) AS v` 及 `COM_STMT_PREPARE("SELECT VERSION(1) AS v")`（于 `com_stmt_prepare` 阶段）均返回 `1582 / 42000`。
- 2026-12-30 修复后复验发现：在 `pkg/session/runtime/planning.rs:3651` 增补 `| "version"` 后，`COM_QUERY` 与 `COM_STMT_PREPARE` 均在预校验阶段直接返回 `[expression:1582]Incorrect parameter count in the call to native function 'version'`（`error_code = 1582, sqlstate = "42000"`），与 Go/MySQL 8.0.46 完全对齐；`pg20_21_mysql_version_arity_1582` 与连续两轮双端参考 `pg20_coexist_version` 均 100% 通过。

## 决策

- 2026-12-30 规划时决定复用原测试入口。复用第 1 项交接的证据格式与清理，独立重放本项输入。
- 2026-12-30 串行窗口修复决策：在获得共享 Rust 文件串行窗口后，仅对 `pkg/session/runtime/planning.rs:3651` 做 1 行最小局部接线修复（保留原有 PingCAP 版权及顶部 `// Copyright 2026 AsterSQL.`）。因 `astersql-session --lib` 存在既有无关编译错误（`row_codec_test.rs:878`），按主调度指示将独立回归单测 `pg20_21_mysql_version_arity_1582` 置于可编译的 `pkg/server/pg_query_test.rs`（已有 `// Copyright 2026 AsterSQL.`）。
- 2026-12-30 收尾与提交决策：因本机缺失精确 PG 18.6 (`180006`) 参考，且 `pkg/server/pg_query_test.rs` 含前置任务 1037 行既有未提交变更、`pkg/server/testdata/pg20_coexist_21_version.py` 与 `docs/rust/pg20-coexist/21-version.md` 为开始前既有未跟踪文件（按 `plan.md` 不可混交或整份误提交，亦不作割裂提交），将全部本项改动保留在工作区并将任务状态更新为 `待回归`（保留本任务文件）供后续 PG 18.6 回归与统一收口提交。

## 实施与恢复

1. 对照现有脚本和说明冻结协议变体、参考输入和期望事件。先用下方命令检查现状，缺断言时在原脚本中补齐再运行。
2. 核 pkg/expression/builtin_info.rs 的 pg_version 和 pkg/parser/mysql/const.rs 的 ServerVersion 来源。A/B、M1/M2 交错执行相同 SELECT version() AS v，检查 ver_shared、零参数、冷热身份与描述。补 VERSION(1) 的 PG 42883、MySQL 1582/42000 和合法重试。
3. 保留 PG→MySQL→PG 及反向交错、常量和适用的重新绑定。分别用各自固定构建校准本方言。A、B 与 M 分别核角色、有效权限、设置和 D/E 数据前后快照，无同名用户对象遮蔽。区分准备对象复用和实际计划缓存命中。同一命令重复时使用新的证据目录和独立对象，按公共规则释放本轮资源，核查清理错误。
4. 生产改动依据记录：
   - `pkg/session/runtime/planning.rs:3651`：在 `validate_function_visibility` 的 MySQL 预执行 arity 校验白名单补 `| "version"`，对应 Go `ErrIncorrectParameterCount` (`1582 / 42000`) 与 MySQL 8.0.46 参考端行为。
   - `pkg/server/pg_query_test.rs`：新增独立回归单测 `pg20_21_mysql_version_arity_1582`，验证 MySQL `SELECT VERSION() AS v` / `WHERE false` / `COM_STMT_PREPARE`、`SELECT VERSION(1) AS v` / `SELECT VERSION(NULL) AS v`（`COM_QUERY` 与 `COM_STMT_PREPARE` 返回 `1582 / 42000`）及恢复查询。

## 验证与接受条件

从仓库根目录领取下述槽位后使用默认 features。首次观测、补断言后及局部修复后使用同一过滤器。输入、断言和实现均未改变时无需重复运行。

    env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_version -- --exact --nocapture --test-threads=1

应能检出的运行期失败包括跨方言复用错误版本、缺失构建来源或错误调用污染后续缓存。若已符合要求，保留当前通过证据。编译失败、准备失败和零测试分别记录。验收要求退出码 0、精确运行 1 个 Rust 测试且通过、无忽略，逐个核对本项预期场景与 events.jsonl、summary.json、清理记录。单独列出本地通过数、具备完整参考和清理证据的唯一场景数及缺口。仅本地通过不能据此声明完整验收。将脱敏证据索引交给大计划 21。

## 结果与回顾

- **格式化**：`DEVELOPER_DIR=/Library/Developer/CommandLineTools rustfmt --edition 2024 --config skip_children=true pkg/session/runtime/planning.rs pkg/server/pg_query_test.rs`（退出码 `0`）
- **Cargo 共享槽位与目录**：`slot-1`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`（退出均已释放锁，无残留）
- **参考环境**：隔离临时 `/tmp/pg20_ref_t21.XXXXXX` 启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46（退出自动停服并删除临时目录，已核验无残留、脱敏审计通过）
- **新增独立回归单测**：
  - 命令：`env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg20_21_mysql_version_arity_1582 -- --exact --nocapture --test-threads=1`
  - 退出码 `0`，`1 passed; 0 failed; 0 ignored; 1368 filtered out`（`0.74s`）
- **双入口集成复验（同输入连续两轮）**：
  - 命令：`env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_version -- --exact --nocapture --test-threads=1`
  - **Run 1**（`target/pg20-coexist-pg20_21_version-3949_62481_1-1798650006294/`）：退出码 `0`，`1 passed; 0 failed; 0 ignored; 1368 filtered out`（`1.31s`）；`passed/unique/raw_case_records = 20/20/20`，`duplicate_case_ids = []`，`business_unique = 16`，`local_passed_unique = 16`，`reference_replayed_unique = 16`，`non_target_pg_diff_and_cleanup_unique = 16`，`full_diff_and_cleanup_unique = 0`，`stage_event_count = 18`，`assertion_count = 1942`，`failed = false`，`cleanup_errors = []`。
  - **Run 2 重复复验**（`target/pg20-coexist-pg20_21_version-4037_62504_1-1798650008022/`）：退出码 `0`，`1 passed; 0 failed; 0 ignored; 1368 filtered out`（`0.90s`）；全部指标与 Run 1 一致（`16 / 16 / 16 / 0 / 1942`），脱敏审计通过。
- **首错与恢复 / 资源基线**：PG `42883`（含显式事务 `E -> 25P02 -> ROLLBACK -> I` 与 RawPgWire `3.0`/`3.2` `[E, Z]`）及 MySQL `1582 / 42000`（`COM_QUERY`、`COM_STMT_PREPARE`、`BEGIN -> error -> ROLLBACK`）均无伪成功帧、无跨连接污染且双入口立即恢复；停服前资源归零期限 `5000ms` 实测 `0ms`（`running_workers/open_contexts/active_executing_queries = 0/0/0`，`copy_out_active_sessions = 0`，`table/query_guards = 0/0`），停服后 `post_close_resource_counts = [0, 0, 0]`、双监听关闭、`D`/`E` 删除并查 `information_schema.schemata` 确认消失。
- **未验证项与重跑条件**：
  1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：提供 PostgreSQL 18.6 (`180006`) 参考实例后以同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 16`。
  2. RealTiKV 持久化存储不在本轮范围（默认 `CreateAnalyzeSession`）。
- **提交状态**：未创建提交。`pkg/server/testdata/pg20_coexist_21_version.py` 与 `docs/rust/pg20-coexist/21-version.md` 为开始前工作区既有未跟踪文件（`??`），`pkg/server/pg_query_test.rs` 含前置任务 1037 行未提交变更，按 `plan.md` 不整份误提交或混交他人改动，也不做与测试割裂的半提交；本项 `pkg/session/runtime/planning.rs`、`pkg/server/pg_query_test.rs`、`pkg/server/testdata/pg20_coexist_21_version.py`、`docs/rust/pg20-coexist/21-version.md` 均保留在工作区等待统一收口。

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
