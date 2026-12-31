# 任务 18: TiDB管理函数入口策略

先读并遵守[公共执行规则](plan.md)，按根 PLANS.md 维护本文件。

批次：【批次 2】 依赖：批次 1 的任务 1

状态：待回归

## 目的与来源

大计划 20 的原任务 18，对应[当前场景说明](../../docs/rust/pg20-coexist/18-tidb_version.md)。MySQL TIDB_VERSION()非NULL并等于当前服务GetTiDBInfo且保持字符串描述；TIDB_VERSION(NULL)为参数个数错误。PG未限定及pg_catalog限定的零参和NULL::text调用均42883，无成功载荷。交错重复并检查数据/角色权限/设置无副作用，错误后双方恢复。成功参考使用固定TiDB或本仓库Go构建，不用普通MySQL未知函数替代。

## 文件和接口

- 已注册测试为 `pkg/server/pg_client_integration_test.rs` 中的 `pg_client_integration_test::pg20_coexist_tidb_version`。沿用现有模块和 run_pg20_coexist_probe。
- 测试脚本为 `pkg/server/testdata/pg20_coexist_18_tidb_version.py`，证据写回 `docs/rust/pg20-coexist/18-tidb_version.md`。本项独占脚本和说明。
- FUNC-MY-ADMIN。从 pkg/server/runtime.rs 的 ConcreteSessionDriver::open_ctx_with_dialect 追踪实际函数选择、类型和结果编码。复用 pkg/server/pg_query_test.rs、pkg/server/pg_types_test.rs 和 pkg/server/pg_extended_test.rs 中的对应断言。生产改动限实测证明缺失的局部接线，在本文件先记录失败、受影响调用和对应独立测试。

## 进度

- [x] (2026-12-30) 核对当前工作区、基线 SHA (`08f434412c6e638fb60914344f44df5da19aabab`)、参考构建（PG 18.4 + 本仓库 Go `tidb-server` unistore）和本项固定输入。
- [x] (2026-12-30) 记录首次基线观测，补齐 `pkg/server/testdata/pg20_coexist_18_tidb_version.py` 全部双入口、元数据、计划缓存区分、双向交错、参考差分和独立连接清理断言，无需生产 Rust 改动。
- [x] (2026-12-30) 同输入复验两次（PG 18.4 + 本仓库 Go `tidb-server`），核清理、脱敏证据与提交范围；因缺失精确 PG 18.6 (`180006`) 参考且独占脚本/说明为开始前既有未跟踪文件不可分离提交，保留任务文件为 `待回归`。

## 发现

- 2026-12-30 静态核对。`_collect_reference_probes` 另读 `TIDB_REFERENCE_HOST` 和 `TIDB_REFERENCE_PORT`，成功证据依赖固定 TiDB 或 Go 构建。已沿 `pkg/server/runtime.rs::ConcreteSessionDriver::open_ctx_with_dialect` → `pkg/expression/builtin.rs::FunctionVisibleInDialect` / `BUILTIN_SPECS` → `pkg/util/printer/printer.rs::GetTiDBInfo` 核实实现路径完整，无生产代码缺口。
- 2026-12-30 首次基线观测（`target/pg20-coexist-pg20_18_tidb_version-82767_59749_1-1798647990127`）：沙盒内连接 `127.0.0.1` 触发 `PermissionError: [Errno 1] Operation not permitted`（仅对测试运行使用沙盒外执行）；原脚本虽返回退出码 `0`，但存在 `task_id` 漂移（`18-tidb_version` vs `pg20_18_tidb_version`）、`assertion_count = 0`、`stage_event_count = 0`、准备/清理/单端参考混入 `business_unique`、`PG20_EXPECTED_TIDB_INFO` 为空时静默跳过比较、缺独立双 PG 连接 A/B 与双向读写映射证明、缺 11 字段 MySQL 列元数据/`WHERE false`/`@@last_plan_from_cache` 区分、缺 `$1::text` 重绑定及 RawPgWire 3.0 帧校验、缺反向交错与独立连接清理核查。
- 2026-12-30 实测环境与行为发现：
  1. 本仓库离线编译 `GOPROXY=off go build ./cmd/tidb-server` 可在 `/tmp` 生成真实 Go `tidb-server`（`-store=unistore`，`8.0.11-TiDB-v8.4.0-this-is-a-placeholder`），作为任务 18 真实 TiDB 参考实例，无需且严禁使用普通 MySQL 替代。
  2. `CreateAnalyzeSession` 下 MySQL `CREATE DATABASE` 建库未执行 PG database ACL 迁移，`has_database_privilege`/`has_schema_privilege`/`has_table_privilege` 返回 `0A000: database ACL requires explicit migration`，因此角色与有效权限快照采用 `session_user, current_user, current_role, pg_has_role(..., 'USAGE'/'MEMBER')` + MySQL `SHOW GRANTS` + 实际 `public.t` 读写核验。
  3. AsterSQL PG `SELECT version()` 返回 `PostgreSQL 18.0 (AsterSQL) compatibility\nRelease Version: ...`（等于 `PG20_EXPECTED_PG_VERSION` 且不等于裸 `GetTiDBInfo()`）；管理信息防泄露断言聚焦于 PG `42883` 错误字段。
  4. MySQL `COM_STMT_PREPARE` + 连续 3 次 `COM_STMT_EXECUTE`（同 `stmt_id = 1`）实测：第 1 次 `prepared_object_reused=false, last_plan_from_cache="0"`，第 2/3 次 `prepared_object_reused=true, last_plan_from_cache="1"`，`show_warnings=[]`，明确区分准备语句对象复用与计划缓存命中。

## 决策

- 2026-12-30 规划时决定复用原测试入口。复用第 1 项交接的证据格式与清理，独立重放本项输入。
- 2026-12-30 实施决策：严格遵守并发隔离，仅更新本项独占的 `pkg/server/testdata/pg20_coexist_18_tidb_version.py`、`docs/rust/pg20-coexist/18-tidb_version.md` 与本任务文件，不触碰 `pkg/server/testdata/pg20_coexist_common.py`、`pkg/server/pg_client_integration_test.rs` 和 `plan.md`。使用离线构建的本仓库 Go `tidb-server`（运行结束自动清理）与隔离 PG 18.4 进行双端真实参考差分；因本机缺失精确 PG 18.6 (`180006`) 且脚本/说明为开始前已存在未跟踪文件（不可整份误提交），任务保留为 `待回归` 等待精确 PG 18.6 参考与统一提交收口。

## 实施与恢复

1. 对照现有脚本和说明冻结协议变体、参考输入和期望事件。先用下方命令检查现状，缺断言时在原脚本中补齐再运行。
2. 核 pkg/util/printer/printer.rs 的 GetTiDBInfo 与 PG20_EXPECTED_TIDB_INFO 非空及本机结果相等。对照 TiDB 的成功列定义及错误参数 1582/42000。PG 在 A/B 分别测未限定和限定名称、零参和定型 NULL，按实际分析阶段记录 42883 并复查角色、权限与业务数据。
3. 保留 PG→MySQL→PG 及反向交错、常量和适用的重新绑定。分别用各自固定构建校准本方言。A、B 与 M 分别核角色、有效权限、设置和 D/E 数据前后快照，无同名用户对象遮蔽。区分准备对象复用和实际计划缓存命中。同一命令重复时使用新的证据目录和独立对象，按公共规则释放本轮资源，核查清理错误。

## 验证与接受条件

从仓库根目录领取下述槽位后使用默认 features。首次观测、补断言后及局部修复后使用同一过滤器。输入、断言和实现均未改变时无需重复运行。

    env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_tidb_version -- --exact --nocapture --test-threads=1

应能检出的运行期失败包括PG 误返回管理内容、MySQL 返回 NULL 或比较因缺少构建身份而被跳过。若已符合要求，保留当前通过证据。编译失败、准备失败和零测试分别记录。验收要求退出码 0、精确运行 1 个 Rust 测试且通过、无忽略，逐个核对本项预期场景与 events.jsonl、summary.json、清理记录。单独列出本地通过数、具备完整参考和清理证据的唯一场景数及缺口。仅本地通过不能据此声明完整验收。将脱敏证据索引交给大计划 21。

## 结果与回顾

- **实际命令**：`env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_tidb_version -- --exact --nocapture --test-threads=1`
- **Cargo 共享槽位与目录**：`slot-1`，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`（退出均已释放锁，无残留）
- **参考实例**：隔离临时 PG 18.4（`server_version_num = 180004`）+ 本仓库 Go `tidb-server -store=unistore`（`8.0.11-TiDB-v8.4.0-this-is-a-placeholder`，退出自动停服并删除临时目录及 `/tmp/pg20_ref_t18_tidb_server`）
- **首次完整双端参考运行**：退出码 `0`，`1 passed; 0 failed; 0 ignored`（`1.37s`）；证据目录 `target/pg20-coexist-pg20_18_tidb_version-89968_60416_1-1798648489394/`；`passed/unique/raw_case_records = 21/21/21`，`duplicate_case_ids = []`，`business_unique = 17`，`local_passed_unique = 17`，`reference_replayed_unique = 17`，`non_target_pg_diff_and_cleanup_unique = 17`，`full_diff_and_cleanup_unique = 0`，`stage_event_count = 23`，`assertion_count = 5969`，`cleanup_errors = []`，PG 18.4 与 Go `tidb-server` 差分均为 `deltas = {}`。
- **同输入重复复验运行**：退出码 `0`，`1 passed; 0 failed; 0 ignored`（`1.41s`）；新证据目录 `target/pg20-coexist-pg20_18_tidb_version-90449_60527_1-1798648528035/`；全部指标与首次完整运行一致（`17 / 17 / 17 / 0 / 5969`），脱敏审计通过。
- **首错与恢复 / 资源基线**：所有 MySQL `1582 / 42000` 与 PG `42883`（含显式事务 `E` 态与 RawPgWire `3.0`/`3.2` 严格 `[E, Z]`）均无伪成功帧、无管理信息泄露且双入口立即恢复；停服前资源归零期限 `5000ms` 实测 `0ms`（`resource_counts = [0, 0, 0]`，`copy_out_active_sessions = 0`，`table/query_guards = 0/0`），停服后双监听关闭、`D`/`E` 删除并查 `information_schema.schemata` 确认消失。
- **未验证项与重跑条件**：
  1. `exact_pg18_6_reference (observed server_version_num=180004, target=180006)`：提供 PostgreSQL 18.6 (`180006`) 与固定 TiDB/Go 参考实例后，用同一命令重跑即可闭合 `full_diff_and_cleanup_unique = 17`。
  2. RealTiKV 持久化存储不在本轮范围（默认使用 `CreateAnalyzeSession`）。
- **提交状态**：未创建提交。`pkg/server/testdata/pg20_coexist_18_tidb_version.py` 与 `docs/rust/pg20-coexist/18-tidb_version.md` 均为开始前工作区既有未跟踪文件（`??`），按 `plan.md` 禁止将开始前既有未跟踪脚本/文档整份误提交，本次更新保留在工作区供后续统一收口。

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
