# 任务 9: 搜索路径与SQL模式隔离

先读并遵守[公共执行规则](plan.md)，按根 PLANS.md 维护本文件。

批次：【批次 2】 依赖：批次 1 的任务 1

状态：待回归

## 目的与来源

大计划 20 的原任务 9，对应[当前场景说明](../../docs/rust/pg20-coexist/9-dialect_settings.md)。A在public和pg_catalog,public间设置search_path；M在空sql_mode和ANSI_QUOTES间切换，分别用合法SHOW与有辨识度的名称/引号探针核真实解析。A→M→A和M→A→M，合法值/非法值及失败后恢复均采证；不以另一方言不合法语法的报错替代隔离。

## 文件和接口

- 已注册测试为 `pkg/server/pg_client_integration_test.rs` 中的 `pg_client_integration_test::pg20_coexist_dialect_settings`。沿用现有模块和 `run_pg20_coexist_probe`（Rust `task_id = "pg20_09_dialect_settings"`）。
- 测试脚本为 `pkg/server/testdata/pg20_coexist_09_dialect_settings.py`，证据写回 `docs/rust/pg20-coexist/9-dialect_settings.md`。本项独占脚本和说明，未修改任何共享 Rust 或共用 Python 文件。
- SESSION-IDENTITY。已静态核对 `pkg/server/pg_session.rs` 的 `PgSession`（`search_path_display`、`effective_explicit_path`、`effective_schema`、`default_path`、`SHOW/SET/RESET search_path` 与 `current_setting`）、`pkg/server/pg_name.rs` 的名称绑定、`pkg/server/pg_catalog.rs` 与 `pkg/server/pg_catalog_query.rs` 的 `current_schema`/`current_schemas` 路由，以及 `pkg/server/conn.rs` 的 MySQL `sql_mode` 错误映射。相邻回归在 `pkg/server/pg_session_test.rs` 与 `pkg/server/conn_test.rs`。本轮实测无生产 bug，未改动生产 Rust 代码。

## 进度

- [x] (2026-12-30) 核对当前工作区、基线 SHA（`08f434412c6e638fb60914344f44df5da19aabab`）、本机参考工具（libpq 18.0 `180000`、PostgreSQL 18.4 `180004`、MySQL 8.0.46）和本项固定输入；确认沙盒内 `rustcodegraph` 返回 `operation not permitted` 并按技能回退 `rg` 与文件读取。
- [x] (2026-12-30) 记录首次基线运行，补齐 `pkg/server/testdata/pg20_coexist_09_dialect_settings.py` 全部断言（`h.check`）、`task_id` 对齐、分阶段事件、Wire Describe 3.0/3.2 探测、PG 可区分名称解析探针（`current_schema()`、`current_schemas(false/true)`、未限定 `t` 的 Simple/Params 文本二进制/Prepared 文本二进制、`pg_namespace` OID）、MySQL `@@sql_mode` + `SHOW SESSION VARIABLES LIKE 'sql_mode'` 与双引号 `COM_QUERY`/`COM_STMT`/`1054`/`42S22` 探针、非法值（PG `42601` / MySQL `1231`/`42000`）原值保留与准备语句恢复、独立清理观察者，以及 PG 18.4 与 MySQL 8.0.46 真实参考重放和差分比对。
- [x] (2026-12-30) 使用隔离临时 PG 18.4 + MySQL 8.0.46 参考实例同输入连续两次复验通过（退出码 0、5108 条断言、0 清理错误、无敏感信息落盘），回填 `docs/rust/pg20-coexist/9-dialect_settings.md`，并核查提交范围保留工作区记录。
- [ ] 待回归条件：提供 PostgreSQL 18.6（`server_version_num = 180006`）精确参考实例复跑以将 `full_diff_and_cleanup_unique` 从 0 闭合至 9，并在仓库层完成对开始前已存在未跟踪文件的基线收敛后再统一提交与删卡。

## 发现

- 2026-12-30 静态核对与首次基线观测（`slot-1`，证据目录 `target/pg20-coexist-pg20_09_dialect_settings-74894_58679_1-1798647204286`）：
  - 原脚本 `task_id` 为 `"pg20_coexist_09_dialect_settings"`，与 Rust `PG20_TASK_ID = "pg20_09_dialect_settings"` 不一致；
  - 原脚本使用裸 `assert` 且未调用 `h.record_stage`，导致 `assertion_count = 0`、`stage_event_count = 0`；
  - 原 `_run_reference_probes` 将单端探测直接记入默认 `category="business"` 且未调用 `mark_pg_reference_replayed` / `mark_mysql_reference_replayed`，也未对未限定表、双引号、准备语句、非法值恢复做双端差分与专用对象清理验证；
  - 原 `_probe_pg` 未覆盖区分 `public` 与 `pg_catalog, public` 实际名称解析的 `current_schema()` / `current_schemas(false/true)`，也未覆盖 PG 二进制扩展协议、`PQdescribePrepared` 元数据一致性、MySQL `SHOW SESSION VARIABLES LIKE 'sql_mode'`、Wire Describe 探测和末尾独立连接终检。
  - 沙盒内本地 TCP `127.0.0.1` 连接报 `PermissionError: [Errno 1] Operation not permitted`，Python 语法检查与静态核查留在沙盒内执行，实机集成测试与隔离临时参考实例启停使用 `BypassSandbox`。
- 2026-12-30 补断言与双端参考复验发现（Run 1 与 Run 2 连续两次均通过）：
  - `SELECT current_schemas(false)` 独立调用未命中 `pg_catalog_query.rs` 路由而进入普通执行器报 `42883: function current_schemas(bigint) does not exist`；通过未限定目录表联合查询 `SELECT current_schemas(false), current_schemas(true) FROM pg_namespace WHERE nspname = 'public'` 命中 `pg_catalog.rs` 并在本地与 PG 18.4 均正确区分 `public`（`["public"]`）与 `pg_catalog, public`（`["pg_catalog", "public"]`），配合 `SELECT current_schema()`（`"public"` vs `"pg_catalog"`）提供直接可区分的名称解析证据。
  - AsterSQL 跨方言 `search_path` / `sql_mode` 隔离完整符合契约：`A -> M -> A`、`M -> A -> M` 与非法值恢复（PG `42601` / MySQL `1231`/`42000`）均保持对端零污染、原值保留、准备语句正常复跑、哨兵 `E.t == [(1, 90)]`，无生产代码 bug。
  - 参考差分核查：PG 18.4 核心语义、命令标签、`42601` 错误码、字段 `name/oid/size/format` 完全一致，仅记录两项非阻断差异（表 OID `1073742146` vs `16384`，以及 `current_schemas` 文本数组引号风格 `{"public"}` vs `{public}`，两者 `oid = 1003` 与解析列表一致）；MySQL 8.0.46 在 `ANSI_QUOTES` 下 `ColumnDefinition41` 元数据完全一致（`metadata_deltas = {}`），`''` 模式下字符串字面量默认 collation `charset` 差异（local `46` `utf8mb4_bin` vs ref `45` `utf8mb4_general_ci`）已如实记录。
  - 已核查两次运行的 `events.jsonl`、`summary.json`、`cleanup_report.json` 无 DSN/口令/取消密钥泄露，临时目录 `/tmp/pg20_ref_t09.*` 与 Cargo 槽位锁均已清理。

## 决策

- 2026-12-30 规划时决定复用原测试入口。复用第 1 项交接的证据格式与清理，独立重放本项输入。
- 2026-12-30 实施决策：严格遵守批次 2 并发写入隔离，仅修改本项独占文件 `pkg/server/testdata/pg20_coexist_09_dialect_settings.py`、`docs/rust/pg20-coexist/9-dialect_settings.md` 与本任务文件，不触碰 `pg20_coexist_common.py`、`pg_client_integration_test.rs` 或 `plan.md`。保留已有 9 项业务用例 ID（`t9_order_a_m_a_{default,3.0,3.2}`、`t9_order_m_a_m_{default,3.0,3.2}`、`t9_invalid_settings_recovery_{default,3.0,3.2}`），将 Wire Describe 归类 `category="probe"`、末尾独立连接终检归类 `category="cleanup"`，参考重放记录为 `stage` 事件并经 `mark_pg_reference_replayed` / `mark_mysql_reference_replayed` 统计。
- 2026-12-30 提交与状态决策：核查 `git status` 确认 `pkg/server/testdata/pg20_coexist_09_dialect_settings.py` 与 `docs/rust/pg20-coexist/9-dialect_settings.md` 均为开始前已存在的未跟踪文件（`??`），按 `plan.md`「不可将开始前的未跟踪脚本或共用文件整份误提交，无法分离时保留记录」不创建提交；同时本机仅有 PG 18.4（`180004`）缺少精确 PG 18.6（`180006`）参考构建导致 `full_diff_and_cleanup_unique = 0`。因此置状态为 `待回归` 并保留本文件，不误删卡。

## 实施与恢复

1. 已升级 `pkg/server/testdata/pg20_coexist_09_dialect_settings.py`：
   - 对齐 `task_id = "pg20_09_dialect_settings"`、`CAPABILITY = "SESSION-IDENTITY.dialect_settings_isolation"`，全部断言经 `h.check(...)` 累计；
   - 新增 `_verify_mapping_and_identity`、`_collect_wire_describe_evidence`（`3.0`/`3.2` `category="probe"`）、`_replay_pg_reference`（专用表完整重放与删表验消失）、`_replay_mysql_reference`（专用库完整重放与删库验消失）、`_compare_with_references` 与 `_verify_independent_cleanup_observers`（`t9_final_cleanup_check`，`category="cleanup"`）；
   - 补齐 `_probe_pg` 的 `current_schema()`、`current_schemas(false/true)`（含 PG `name[]` 数组解析与引号格式差异透明记录）、未限定 `t` 的 Simple / `PQexecParams` 文本与二进制 / `PQprepare`+`PQdescribePrepared`+`PQexecPrepared` 文本与二进制、`pg_namespace` OID 元数据核验；
   - 补齐 `_probe_mysql` 的 `SHOW SESSION VARIABLES LIKE 'sql_mode'`、`ColumnDefinition41` 全字段核验、`1054`/`42S22` 无伪成功帧诊断及错误后健康探针；
   - 3 协议模式（`default`/`3.0`/`3.2`）× 3 业务场景（`A->M->A`、`M->A->M`、非法值与恢复）完整记录分阶段事件、哨兵 `E.t` 校验、参考差分与清理标记。
2. 已更新 `docs/rust/pg20-coexist/9-dialect_settings.md` 回填实测命令、槽位、退出码、测试数、唯一业务数、断言数、资源基线、元数据差异、缺口与脱敏证据索引。

## 验证与接受条件

从仓库根目录领取下述槽位后使用默认 features。首次观测、补断言后及局部修复后使用同一过滤器：

    env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_dialect_settings -- --exact --nocapture --test-threads=1

验收结果：

- 语法检查（沙盒内）：`python3 -B -c "import ast; ast.parse(open('pkg/server/testdata/pg20_coexist_09_dialect_settings.py').read()); print('syntax ok')"` 退出码 `0`。
- 首次基线观测（补断言前，无参考实例）：槽位 `slot-1`（`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`），退出码 `0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（`1.10s`），证据目录 `target/pg20-coexist-pg20_09_dialect_settings-74894_58679_1-1798647204286`（`assertions=0`, `ref_replayed_unique=0`）。
- 补断言后双端参考验证（Run 1）与同输入重复复验（Run 2）：
  - 槽位与绝对路径 `CARGO_TARGET_DIR`：Run 1 与 Run 2 均为 `slot-1`（`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`，锁已释放）。
  - 参考实例：隔离临时 `/tmp/pg20_ref_t09.XXXXXX` 内启停 PostgreSQL 18.4（`server_version_num = 180004`）与 MySQL 8.0.46（退出 `trap` 已停服并删除临时目录，无敏感信息落盘）。
  - 退出码：Run 1 `0`（`1.32s`），Run 2 `0`（`1.33s`）。
  - Rust 测试数：两次均为 `1 passed; 0 failed; 0 ignored; 1366 filtered out`。
  - 有效数（Run 1 & Run 2 完全一致）：`passed/unique/raw_case_records = 12/12/12`（`duplicate_case_ids = []`），`business_unique = 9`，`local_passed_unique = 9`，`reference_replayed_unique = 9`（PG 18.4 + MySQL 8.0.46），`non_target_pg_diff_and_cleanup_unique = 9`，`full_diff_and_cleanup_unique = 0`，`stage_event_count = 41`（`events.jsonl` 共 53 行），`assertion_count = 5108`，`failed = false`，`cleanup_errors = []`。
  - 资源与清理基线：停服前 `drain_deadline_ms = 5000` / `drain_elapsed_ms = 0` / Run 1 `resource_counts = [0, 0, 1]`、Run 2 `[0, 0, 0]` / `running_workers = 0` / `open_contexts = 0` / `active_executing_queries = 0` / `copy_out_active_sessions = 0` / `table_guards = 0` / `query_guards = 0`；停服后 `post_close_resource_counts = [0, 0, 0]`，`pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 均已删除并经 `information_schema.schemata` 验证消失。
  - 脱敏证据目录：
    - Run 1：`target/pg20-coexist-pg20_09_dialect_settings-78802_59169_1-1798647583867`
    - Run 2：`target/pg20-coexist-pg20_09_dialect_settings-79212_59231_1-1798647617399`

## 结果与回顾

- 任务 9 全部脚本断言（5108 条）、可区分名称与引号解析探针、PG 18.4 与 MySQL 8.0.46 真实参考重放及差分比对、非法值保留与准备语句恢复、独立连接清理核验及证据文档均已完成并通过连续两次同输入实机复验，未修改任何共享文件，无生产代码缺陷。
- 缺口：`exact_pg18_6_reference (observed server_version_num=180004, target=180006)` 与 `CreateAnalyzeSession` 测试存储（RealTiKV 在范围外）。
- 提交状态：未提交（`pkg/server/testdata/pg20_coexist_09_dialect_settings.py` 与 `docs/rust/pg20-coexist/9-dialect_settings.md` 为开始前已存在的未跟踪文件，按 `plan.md` 不可整份误提交，已保留工作区记录并置任务状态为 `待回归`）。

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
