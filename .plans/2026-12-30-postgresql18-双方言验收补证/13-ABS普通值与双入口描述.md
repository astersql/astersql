# 任务 13: ABS普通值与双入口描述

先读并遵守[公共执行规则](plan.md)，按根 PLANS.md 维护本文件。

批次：【批次 2】 依赖：批次 1 的任务 1

状态：待回归

## 目的与来源

大计划 20 的原任务 13，对应[当前场景说明](../../docs/rust/pg20-coexist/13-abs_values.md)。PG int4/int8和MySQL CAST AS SIGNED分别绑定-1、0、1并用显式CAST字面量复验。P→M→P与反序均为1、0、1；PG OID23/20、宽4/8、typmod=-1，MySQL BIGINT code8且非unsigned，完整列定义按自身参考核。复用signed_abs_protocol_contract，补齐四端实际差分。

## 文件和接口

- 已注册测试为 `pkg/server/pg_client_integration_test.rs` 中的 `pg_client_integration_test::pg20_coexist_abs_values`。沿用现有模块和 `run_pg20_coexist_probe`。
- 测试脚本为 `pkg/server/testdata/pg20_coexist_13_abs_values.py`，证据写回 `docs/rust/pg20-coexist/13-abs_values.md`。本项独占脚本和说明。已在 `pkg/server/testdata/pg20_coexist_common.py` 末尾纯增量补齐供任务 13–17 复用的 ABS 共用描述断言与四端字段比较接口：
  - 常量：`ABS_PG_INT4_SPEC`、`ABS_PG_INT8_SPEC`、`ABS_PG_TYPE_SPECS`、`ABS_PG_FIELD_KEYS`、`ABS_MYSQL_COL_KEYS`
  - 辅助函数：`abs_pg_spec`、`abs_pg_encode_param`、`abs_pg_expected_cell`、`abs_normalize_pg_field`、`abs_normalize_mysql_column`、`abs_is_tidb_plan_cache_skip_warning`、`abs_assert_pg_field`、`abs_assert_mysql_column`、`abs_compare_pg_field_with_ref`、`abs_compare_mysql_column_with_ref`、`abs_compare_four_endpoints`、`abs_assert_pg_error_no_result`、`abs_assert_mysql_error_no_result`
- FUNC-ID-ABS。已核对 `pkg/server/runtime.rs::ConcreteSessionDriver::open_ctx_with_dialect`、`pkg/session/runtime/control.rs::execute_protocol_statement` 与 `pkg/server/pg_query_test.rs::signed_abs_protocol_contract`（通过 `pg_function_01` 实测通过）。本项无生产代码改动。

## 进度

- [x] (2026-12-30) 核对当前工作区、基线 SHA（`08f434412c6e638fb60914344f44df5da19aabab`）、本机参考工具（libpq 18.0、PostgreSQL 18.4、MySQL 8.0.46）和本项固定输入。
- [x] (2026-12-30) 记录首次基线运行与 `pg_query_test::pg_function_01` 验证；在 `pg20_coexist_common.py` 补齐 ABS 共用描述断言与四端比较接口（供 14–17 复用），升级 `pg20_coexist_13_abs_values.py` 与 `docs/rust/pg20-coexist/13-abs_values.md` 覆盖未限定与 `pg_catalog.abs(CAST(... AS integer|bigint))`、重绑循环、NULL/零行/错误描述、完整四端字段比较与独立清理核验。
- [x] (2026-12-30) 同输入连续两次使用隔离临时 PG 18.4 + MySQL 8.0.46 参考实例复验通过（退出码 0、9457 条断言、0 清理错误），核查提交范围（三份文件均在开始前即未跟踪，按 `plan.md` 不整份误提交，保留工作区记录）。
- [ ] 待回归条件：提供 PostgreSQL 18.6（`server_version_num = 180006`）精确参考实例复跑以将 `full_diff_and_cleanup_unique` 从 0 闭合至 9，并在仓库统一基线收敛后执行提交与删卡。

## 发现

- 2026-12-30 静态核对：`_check_optional_references` 原仅核值，未调用 `mark_*_reference_replayed`、未按签名逐项关联本地与参考完整列定义，且旧脚本未计 `assertion_count`、未记录 `stage` 事件、未区分 `probe`/`business`/`cleanup` 分类，缺少 `pg_catalog.abs(CAST($1 AS integer|bigint))` 对照。
- 2026-12-30 基线实测：`pg_query_test::pg_function_01`（`signed_abs_protocol_contract`）实测通过（`1 passed`）；旧 `pg20_coexist_abs_values` 退出码 0 但 `assertions = 0`、`ref_replayed_unique = 0`。沙盒内 `127.0.0.1` 连接报 `Operation not permitted`，实机集成测试与临时参考库使用 `BypassSandbox`。
- 2026-12-30 四端差分实测发现：
  - PG Local vs PG 18.4（`180004`）：`int4`（23/4/−1）与 `int8`（20/8/−1）在未限定及 `pg_catalog.abs(CAST(... AS integer|bigint))`、Simple/`PQexecParams`/`PQprepare`/`PQdescribePrepared`/`PQexecPrepared`/RawPgWire、text/binary、NULL、`WHERE 1=0` 与 `abs()` `42883` 下全部 7 项字段（`name`/`oid`/`size`/`mod`/`format`/`table`/`attribute`）严格相等（`exact_field_match = true`, `metadata_deltas = {}`）。
  - MySQL Local vs MySQL 8.0.46：核心列身份（`catalog="def"`, `schema=""`, `table=""`, `org_table=""`, `name="v"`, `org_name=""`, `type_code=8`, `(flags & UNSIGNED)==0`, `(flags & BINARY)!=0`, `charset=63`, `decimals=0`）与全部值、NULL、零行、`1582/42000` 错误行为完全一致。同时捕获到两类真实的 AsterSQL/TiDB 与 MySQL 8 差异并显式记录在 `metadata_deltas` / `warnings_delta` 中：
    1. `length`：AsterSQL/TiDB 返回 `22`，MySQL 8.0.46 返回 `21`；
    2. `COM_STMT_PREPARE`/`COM_STMT_EXECUTE`：AsterSQL `flags = 129`（`NOT_NULL|BINARY`）vs MySQL 8 `flags = 128`（`BINARY`）；且 AsterSQL 遵循 Go TiDB `pkg/planner/core/plan_cacheable_checker.go:616` 的 `PhysicalTableDual` 计划缓存逻辑，在执行无 `FROM` 参数化语句时发出 `Warning 1105: skip prepared plan-cache: get a TableDual plan`（`local_warnings = 1` vs `ref_warnings = 0`）。已通过每次执行后的 `SHOW WARNINGS` 严格校验仅允许 `1105 skip prepared plan-cache:`，杜绝任何数据/类型/溢出告警漏检；`COM_QUERY` 仍严格要求 `warnings == 0` 且 `SHOW WARNINGS == []`。

## 决策

- 2026-12-30 规划时决定复用原测试入口。复用第 1 项交接的证据格式与清理，独立重放本项输入。
- 2026-12-30 决定将 ABS 组共用断言与四端比较接口以纯增量方式放在 `pkg/server/testdata/pg20_coexist_common.py` 末尾，保证与并发中的任务 2、3、22 零冲突且向批次 3（任务 14–17）提供稳定接口。
- 2026-12-30 核对 Git 状态后决定不创建提交并保持本任务为 `待回归`：原因一是本项修改的 3 个文件（`pg20_coexist_common.py`、`pg20_coexist_13_abs_values.py`、`docs/rust/pg20-coexist/13-abs_values.md`）在开始前均为未跟踪文件（`??`），按 `plan.md`「不可将开始前的未跟踪脚本或共用文件整份误提交，无法分离时保留记录」无法分离提交；原因二是本机缺少 PG 18.6（`180006`）参考构建导致 `full_diff_and_cleanup_unique = 0`。所有批次 2 产物与 ABS 共用接口均已就位并复验通过，不阻塞批次 3（任务 14–17）推进。

## 实施与恢复

1. 在 `pkg/server/testdata/pg20_coexist_common.py` 末尾新增 ABS 规范常量与 13 个共用函数，按输入与格式完成单端描述断言（PG `table=0`/`attribute=0`、MySQL `catalog`/`schema`/`table`/`org_table`/`name`/`org_name`/`type_code`/`flags`/`charset`/`length`/`decimals`/`warnings`）与四端差分比较，如实保留 `metadata_deltas` 与 `warnings_delta`。
2. 升级 `pkg/server/testdata/pg20_coexist_13_abs_values.py`：对齐 `task_id = "pg20_13_abs_values"`，覆盖未限定 `abs(...)` 与 `pg_catalog.abs(CAST(... AS integer|bigint))`、Simple/`PQexecParams`/`PQprepare`/`PQdescribePrepared`/`PQexecPrepared`/RawPgWire（3.0/3.2）、`P→M→P` 与 `M→P→M` 交错及重绑循环 `(-1, 0, 1, -1)`、NULL/零行/错误描述与恢复、PG 18.4 与 MySQL 8.0.46 真实参考重放和独立连接清理复核。
3. 回填实测证据、四端差分结论、缺口与证据索引至 `docs/rust/pg20-coexist/13-abs_values.md`。

## 验证与接受条件

从仓库根目录领取下述槽位后使用默认 features。首次观测、补断言后及局部修复后使用同一过滤器：

    env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_client_integration_test::pg20_coexist_abs_values -- --exact --nocapture --test-threads=1

关联契约测试：

    env -u LDFLAGS cargo test --locked -p astersql-server --lib pg_query_test::pg_function_01 -- --exact --nocapture --test-threads=1

验收结果：

- 槽位：`slot-1`；绝对路径 `CARGO_TARGET_DIR`：`/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`（锁已释放）
- `pg_query_test::pg_function_01`：退出码 `0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（`2.81s`）
- `pg_client_integration_test::pg20_coexist_abs_values`（首次完整双端参考 & 同输入重复复验）：两次均退出码 `0`，`1 passed; 0 failed; 0 ignored; 1366 filtered out`（`14.11s` / `9.50s`）
- 有效数：`passed/unique/raw_case_records = 13/13/13`（`duplicate_case_ids = []`），`business_unique = 9`，`local_passed_unique = 9`，`reference_replayed_unique = 9`（PG 18.4 + MySQL 8.0.46），`non_target_pg_diff_and_cleanup_unique = 9`，`full_diff_and_cleanup_unique = 0`，`stage_event_count = 30`，`assertion_count = 9457`，`cleanup_errors = []`
- 资源与清理基线：停服前 `drain_deadline_ms = 5000` / `drain_elapsed_ms = 0` / `resource_counts = [0, 0, 0]` / `copy_out_active_sessions = 0` / `table_guards = 0` / `query_guards = 0`；停服后 `post_close_resource_counts = [0, 0, 0]`，`pg_listener_closed = true`，`mysql_listener_closed = true`，`D`/`E` 均已删除且经 `information_schema.schemata` 验证消失；`/tmp/pg20_ref_t13.*` 无残留。
- 脱敏证据目录：
  - 改动前基线观测：`target/pg20-coexist-pg20_13_abs_values-79691_56348_1-1798645368943`
  - 首次完整双端参考：`target/pg20-coexist-pg20_13_abs_values-60774_56769_1-1798645941739`
  - 同输入重复复验：`target/pg20-coexist-pg20_13_abs_values-63256_56866_1-1798646002537`

## 结果与回顾

- 任务 13 的双入口验收脚本、ABS 共用字段比较接口（交接任务 14–17）及实测文档均已落地，并通过 `pg_function_01` 与连续两次带 PG 18.4 + MySQL 8.0.46 真实参考重放的实机验证（9457 条断言、0 清理错误）。
- 保留 `待回归` 与本任务文件、不误提交开始前已未跟踪的文件：待提供 PG `180006` 参考实例复跑闭合 `full_diff_and_cleanup_unique = 9`，并在仓库统一收敛既有未跟踪基线后完成最终提交与删卡。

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
