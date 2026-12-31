# 任务 20: CONCAT同名异义交错缓存

先读并遵守[公共执行规则](plan.md)，按根 PLANS.md 维护本文件。

批次：【批次 2】 依赖：批次 1 的任务 1

状态：待回归

## 目的与来源

大计划 20 的原任务 20，对应[当前场景说明](../../docs/rust/pg20-coexist/20-concat.md)。PG concat定型text参数a,NULL,b得ab，全typed NULL得非NULL空串；MySQL CAST AS CHAR参数对应场景均SQL NULL。Simple和准备后交错重绑/重复执行/反向顺序，记录实际缓存命中或复用身份且保留两端各自列定义；不能只核首次冷执行，不能以同名强行共用NULL策略。

## 文件和接口

- 已注册测试为 `pkg/server/pg_client_integration_test.rs` 中的 `pg_client_integration_test::pg20_coexist_concat`。沿用现有模块和 run_pg20_coexist_probe。
- 测试脚本为 `pkg/server/testdata/pg20_coexist_20_concat.py`，证据写回 `docs/rust/pg20-coexist/20-concat.md`。本项独占脚本和说明。
- FUNC-SPLIT-NULL。从 pkg/server/runtime.rs 的 ConcreteSessionDriver::open_ctx_with_dialect 追踪实际函数选择、类型和结果编码。复用 pkg/server/pg_query_test.rs、pkg/server/pg_types_test.rs 和 pkg/server/pg_extended_test.rs 中的对应断言。生产改动限实测证明缺失的局部接线，在本文件先记录失败、受影响调用和对应独立测试。

## 进度

- [x] (2026-12-30) 核对当前工作区、基线 SHA (`08f434412c6e638fb60914344f44df5da19aabab`)、参考构建（PG 18.4 + MySQL 8.0.46）和本项固定输入。
- [x] (2026-12-30) 记录首次运行失败，定位并完成 `pkg/session/runtime/source.rs:2241` 真实生产 Bug 的 1 处最小修复及独立回归单测 `pkg/server/pg_query_test.rs::mysql_table_concat_prepared_and_plan_cache_isolation`，补齐 `pkg/server/testdata/pg20_coexist_20_concat.py` 全部双入口、元数据、计划缓存区分、正反序交错、参考差分和独立连接清理断言。
- [x] (2026-12-30) 同输入复验两次（PG 18.4 + MySQL 8.0.46），核清理、脱敏证据与提交范围；因缺失精确 PG 18.6 (`180006`) 参考且改动文件为开始前既有未跟踪/已含既有未提交修改的文件不可分离提交，保留任务文件为 `待回归`。

## 发现

- 2026-12-30 静态核对。脚本已有标量与表上重绑及 `_last_plan_from_cache` 记录，但采到标志不代表该轮命中，且缺少 `task_id` 对齐、`h.check` 计数、双 PG 连接 A/B、双向读写/遮蔽校验、RawPgWire 3.0 与 0 字节 `DataRow` 载荷检查、零参 `42883`/`1582` 恢复、正反序绑定与完整参考重放。
- 2026-12-30 **实测发现真实生产 Bug（修复前基线脚本首次运行即复现）**：
  - 失败现象：沙盒内连接 `127.0.0.1` 触发 `Operation not permitted`（测试运行切换沙盒外）；在 `target/pg20-coexist-pg20_20_concat-92540_60810_1-1798648725982` 与补断言后 `target/pg20-coexist-pg20_20_concat-96602_61336_1-1798649155787` 中，MySQL 表查询 `SELECT CONCAT(CAST(v AS CHAR), CAST(? AS CHAR)) AS v FROM <D>.t WHERE id = ?` 的 `COM_STMT_PREPARE` 成功，但 `COM_STMT_EXECUTE` 返回 `error_code: 1054, sqlstate: 42S22, message: "build conditional projection: [planner:1054]Unknown column 'v' in 'expression'"`。
  - 受影响调用链：`pkg/server/runtime.rs::ConcreteSessionDriver::open_ctx_with_dialect` → `pkg/session/runtime/control.rs::execute_protocol_statement` → `pkg/session/runtime/source.rs`（第 2232–2246 行构造 `conditional_sources`，第 2921–2936 行对命中 `is_mysql_function_projection` 的表达式调用 `mysql_conditional_projection_value`）→ `pkg/session/runtime/query.rs:6280`（`is_mysql_function_projection` 已包含 `"concat"`）与 `query.rs:6487`（`PlannerBuildSimpleExpr`）。
  - 根因：`pkg/session/runtime/source.rs:2241` 的 `conditional_sources` 白名单漏写了 `"concat"`，导致带表列的 MySQL `CONCAT(...)` 传入空 `TableInfo { Columns: [] }`。
  - 对应独立测试：`pkg/server/pg_query_test.rs::mysql_table_concat_prepared_and_plan_cache_isolation`（已验证通过，`1 passed`）。
- 2026-12-30 计划缓存与四端参考实测行为：
  1. 标量带参 MySQL `SELECT CONCAT(CAST(? AS CHAR), ...)` 无 `FROM`，命中 Go TiDB `PlanKind::Dual` 跳过物理计划缓存策略（`@@last_plan_from_cache = "0"`，`SHOW WARNINGS` 输出 `1105: skip prepared plan-cache: get a TableDual plan`），但 12 次执行均复用同一 `stmt_id = 1`；脚本如实区分“准备语句对象复用”与“实际计划缓存命中”，绝不伪报命中。
  2. 表查询 MySQL `SELECT CONCAT(CAST(v AS CHAR), CAST(? AS CHAR)) AS v FROM <D>.t WHERE id = ?`（`stmt_id = 2`）：首次 `('_suf', 1)` 冷执行为 `"0"`；后续非 NULL 参数（包括 `id=2, v=NULL` 列值 NULL 返回 `SQL NULL` 的热执行以及反序第 2 轮和第 3 轮）均实测命中计划缓存 `@@last_plan_from_cache = "1"` 且 `warnings = 0`；NULL 参数执行复用 `stmt_id = 2` 且 `@@last_plan_from_cache = "0"`。
  3. MySQL 8.0.46 参考实测：`COM_QUERY` 返回 `type_code = 253 (VAR_STRING), charset = 45`（`all_null` 时 `length = 0`），`COM_STMT_PREPARE/EXECUTE` 返回 `type_code = 250 (MEDIUM_BLOB), charset = 45`；AsterSQL/TiDB 返回 `type_code = 252 (BLOB), charset = 46, length = 67108860`。差异全部如实记录在 `events.jsonl` 的 `deltas` 字段，不伪报相等。PG 侧 7 字段 `RowDescription` 及 RawPgWire `000100000000` 0 字节 `DataRow` 与 PG 18.4 零差异。
- 2026-12-30 既有无关失败记录（未越界修改）：
  1. `astersql-session --lib` 单测目标因既有未提交改动 `pkg/session/runtime/row_codec_test.rs:878` 报 `ConcreteRecordSet` 未实现 `Debug` 编译失败；
  2. `pkg/server/pg_extended_test.rs::pg_function_22` 在第 32310 行报 `SELECT CONCAT(?, 'b')` prepare 元数据 `(253, 128, 46, 4, 31) != (253, 0, 46, 8, 31)`，与本次 `source.rs:2241` 修改无关。

## 决策

- 2026-12-30 规划时决定复用原测试入口。复用第 1 项交接的证据格式与清理，独立重放本项输入。
- 2026-12-30 生产修复决策（获主调度批准方案 A，确认并行任务 14/21/25 不涉及 `pkg/session/runtime/`）：仅在 `pkg/session/runtime/source.rs:2241` 增补 `"concat"` 1 处最小改动；因 `astersql-session --lib` 单测受既有无关 `row_codec_test.rs:878` 阻塞编译，将独立回归单测放入可编译运行的 `pkg/server/pg_query_test.rs::mysql_table_concat_prepared_and_plan_cache_isolation`（仅对本次修改的 2 个 Rust 文件运行 `rustfmt --edition 2024 --config skip_children=true`）。
- 2026-12-30 收尾决策：因本机缺失精确 PG 18.6 (`180006`) 参考，且修改涉及的脚本/文档为开始前既有未跟踪文件、Rust 文件已有开始前工作区修改无法安全分离提交，按 `plan.md` 与 `do-task-plans` 规则保留工作区变更不创建混杂提交，将本任务标为 `待回归` 并保留任务文件。

## 实施与恢复

1. 对照现有脚本和说明冻结协议变体、参考输入和期望事件。先用下方命令检查现状，缺断言时在原脚本中补齐再运行。
2. 保留 a/NULL/b、全 NULL 和 x/y/z 控制组，绑定顺序正反交错。在各次执行后立即记录语句 ID、参数、复用身份与实际命中标志，区分冷执行与复用。PG 文本 25/-1/-1 的零字节值与 MySQL SQL NULL 分开核，表行和角色设置保持原状。
3. 保留 PG→MySQL→PG 及反向交错、常量和适用的重新绑定。分别用各自固定构建校准本方言。A、B 与 M 分别核角色、有效权限、设置和 D/E 数据前后快照，无同名用户对象遮蔽。区分准备对象复用和实际计划缓存命中。同一命令重复时使用新的证据目录和独立对象，按公共规则释放本轮资源，核查清理错误。

## 验证与接受条件

从仓库根目录领取下述槽位后使用默认 features。首次观测、补断言后及局部修复后使用同一过滤器。输入、断言和实现均未改变时无需重复运行。

    env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_concat -- --exact --nocapture --test-threads=1

应能检出的运行期失败包括热执行后 PG 返回 NULL、MySQL 返回空串或缺少复用证据却声称命中。若已符合要求，保留当前通过证据。编译失败、准备失败和零测试分别记录。验收要求退出码 0、精确运行 1 个 Rust 测试且通过、无忽略，逐个核对本项预期场景与 events.jsonl、summary.json、清理记录。单独列出本地通过数、具备完整参考和清理证据的唯一场景数及缺口。仅本地通过不能据此声明完整验收。将脱敏证据索引交给大计划 21。

## 结果与回顾

- **实际命令与结果**：
  1. `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::mysql_table_concat_prepared_and_plan_cache_isolation -- --exact --nocapture --test-threads=1`（`slot-1`，沙盒内）：退出码 `0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（`0.50s`）。
  2. `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg_function_15 -- --exact --nocapture --test-threads=1`（`slot-1`）：退出码 `0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（`0.64s`）。
  3. `env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_concat -- --exact --nocapture --test-threads=1`（`slot-1`，隔离 PG 18.4 + MySQL 8.0.46）：
     - 最终运行 1：退出码 `0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（`1.26s`），证据目录 `target/pg20-coexist-pg20_20_concat-1082_61924_1-1798649693393/`；
     - 最终运行 2（同输入重复复验）：退出码 `0`，`1 passed; 0 failed; 0 ignored; 1367 filtered out`（`0.94s`），证据目录 `target/pg20-coexist-pg20_20_concat-1157_61943_1-1798649695128/`。
- **Cargo 共享槽位与目录**：`slot-1`（`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`）；首次修复验证用 `slot-4`；所有槽位锁退出均已释放。
- **有效数与指标（两次最终运行完全一致）**：`passed/unique/raw_case_records = 16/16/16`，`duplicate_case_ids = []`，`business_unique = 12`，`local_passed_unique = 12`，`reference_replayed_unique = 12`，`non_target_pg_diff_and_cleanup_unique = 12`，`full_diff_and_cleanup_unique = 0`，`stage_event_count = 12`（`events.jsonl` 28 行），`assertion_count = 2809`，`cleanup_errors = []`，脱敏审计零敏感信息泄露。
- **首错与恢复 / 资源基线**：PG 零参 `42883`（含显式事务 `E -> ROLLBACK`）与 MySQL 零参 `1582 / 42000` 均无伪成功帧且双入口立即恢复；停服前资源归零期限 `5000ms` 实测 `0ms`（`running_workers=0`, `open_contexts=0`, `active_executing_queries=0`, `copy_out_active_sessions=0`, `table/query_guards=0/0`），停服后 `post_close_resource_counts = [0, 0, 0]`、双监听关闭、`D`/`E` 删除并查 `information_schema.schemata` 确认消失。
- **未验证项与重跑条件**：
  1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：提供 PostgreSQL 18.6 (`180006`) 与 MySQL 8 参考后，用同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 12`。
  2. RealTiKV 持久化存储（范围外，默认 `CreateAnalyzeSession`）。
- **提交状态**：未创建提交。`pkg/server/testdata/pg20_coexist_20_concat.py` 与 `docs/rust/pg20-coexist/20-concat.md` 为开始前工作区既有未跟踪文件（`??`），`pkg/session/runtime/source.rs` 与 `pkg/server/pg_query_test.rs` 在任务开始前即含其他工作区未提交修改，按 `plan.md` 与 `do-task-plans` 规则不可将开始前未跟踪文件或混杂工作区差异整份误提交，本次改动保留在工作区并已在文档与交接报告中如实记录。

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
