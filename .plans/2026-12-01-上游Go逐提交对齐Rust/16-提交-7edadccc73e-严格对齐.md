# 任务 16 · 7edadccc73e 严格对齐 Rust

登记空间函数名称和错误码，并核对解析可见行为。

状态：未开始

批次：【批次 1】　依赖批次：无

来源提交 `7edadccc73e0c623916dad6004006f503afc9e2e`，父提交 `cf7274314825133a6e2411f4b13d76f10d482663`。

原始标题：parser: add the geospatial function names and error codes (#72187)

预计会话范围为这一条来源提交的增量，共 8 个路径变更。执行前阅读 [公共执行规则](plan.md)。

## 提交对齐范围硬约束

对每项实现标记下方的 Δ 编号；局部接线需给出缺少它时无法观察本提交行为的原因。只移植本次差异和原测试意图。已等价的分支记录当前证据。

## 文件

以下路径取自来源提交，与第一父比较。R 同时列出迁移前后位置。Rust 文件、同目录说明及 Cargo 入口分别列在后面的同步清单和验证命令中。

| 编号 | Git | 来源路径 | Rust 候选或核查点 |
| --- | --- | --- | --- |
| Δ1 | M | `pkg/parser/ast/functions.go` | `pkg/parser/ast/functions.rs` |
| Δ2 | M | `pkg/parser/mysql/BUILD.bazel` | 核查依赖、生成链或目标声明 |
| Δ3 | M | `pkg/parser/mysql/errcode.go` | `pkg/parser/mysql/errcode.rs` |
| Δ4 | M | `pkg/parser/mysql/errname.go` | `pkg/parser/mysql/errname.rs` |
| Δ5 | M | `pkg/parser/mysql/error_test.go` | `pkg/parser/mysql/error_test.rs` |
| Δ6 | M | `pkg/parser/mysql/state.go` | `pkg/parser/mysql/state.rs` |
| Δ7 | A | `tests/integrationtest/r/geometry_function_names.result` | 原用例输入、预期输出或运行入口 |
| Δ8 | A | `tests/integrationtest/t/geometry_function_names.test` | 原用例输入、预期输出或运行入口 |

## 上下文

从「登记空间函数名称和错误码，并核对解析可见行为」的实际调用路径开始，按下方 Δ 将各处分支和验证关联到同一来源 SHA。
本卡可从规划基线独立开始。

## Go 变更定位清单

行号对应来源父树与提交树，以 `−旧起点,行数 / +新起点,行数` 表示；省略行数为一行。每项回到该 SHA 的完整差异审核。

**Δ1　`pkg/parser/ast/functions.go`**

- `包声明、导入或声明块`　-380,0/+381,128

- Δ2　`pkg/parser/mysql/BUILD.bazel`　-37/+37

**Δ3　`pkg/parser/mysql/errcode.go`**

- `包声明、导入或声明块`　-887,0/+888,4, -889,0/+894,4, -913,0/+922, -914,0/+924,7, -936,0/+953,11

**Δ4　`pkg/parser/mysql/errname.go`**

- `MySQLErrName`　-941,0/+942,27

**Δ5　`pkg/parser/mysql/error_test.go`**

- `包声明、导入或声明块`　-16,0/+17
- `TestGISErrors`　-34,0/+36,75

**Δ6　`pkg/parser/mysql/state.go`**

- `MySQLState`　-264,0/+265,18

- Δ7　`tests/integrationtest/r/geometry_function_names.result`　-0,0/+1,232
- Δ8　`tests/integrationtest/t/geometry_function_names.test`　-0,0/+1,252

## Rust 说明文档同步清单

对照规划基线逐文件判定。A 为拟新增，M 为确认有差异时修改，D/R 先核对仍保留的行为及消费者。排除项仍需接线和测试，可复用其他已证实的入口并在本卡修正落点。

| 动作 | Rust 路径 | 对应说明 / manifest | 归属或已定位符号 |
| --- | --- | --- | --- |
| M | `pkg/parser/ast/functions.rs`（现有） | 更新 `pkg/parser/ast/functions.rs.md`；已有条目，计数不变 | `pkg/parser/ast/functions.go` |
| M | `pkg/parser/mysql/errcode.rs`（现有） | 更新 `pkg/parser/mysql/errcode.rs.md`；已有条目，计数不变 | `pkg/parser/mysql/errcode.go` |
| M | `pkg/parser/mysql/errname.rs`（现有） | 更新 `pkg/parser/mysql/errname.rs.md`；已有条目，计数不变 | `MYSQL_ERR_NAME` |
| 排除 | `pkg/parser/mysql/error_test.rs`（现有） | 独立测试或测试支持，无需说明条目 | `pkg/parser/mysql/error_test.go` |
| M | `pkg/parser/mysql/state.rs`（现有） | 更新 `pkg/parser/mysql/state.rs.md`；已有条目，计数不变 | `MySQLState` |
| 排除 | `pkg/parser/ast/functions_test.rs`（现有） | 独立测试或测试支持，无需说明条目 | `本包定向验证` |

## 测试计划

验收行为：登记空间函数名称和错误码，并核对解析可见行为。
先核对原用例的准备数据、输入、返回/错误及最终状态。下表的“已有”仅说明函数存在；断言缺分支时先补红灯。拟补的测试名供执行期接入，优先扩充已证明能覆盖该场景的既有用例。

| 独立 Rust 文件 | 已有过滤名 | 拟补过滤名 |
| --- | --- | --- |
| `pkg/parser/ast/functions_test.rs` | — | `test_functions_commit_7edadcc` |
| `pkg/parser/mysql/error_test.rs` | — | `TestGISErrors` |

- Δ5 原用例 `TestGISErrors`。断言取样 `require.Equal(t, want.state, e.State, "error %d", code)`、`require.Equal(t, want.msg, e.Message, "error %d", code)`。

## 步骤

1. 阅读父提交差异与定位清单，先核实后继提交和当前分支的保留行为。
2. 以本卡的独立测试覆盖变更前后的可观察差异，手动核对每个 Δ 的条件与结果。按文件清单接入所需的最小实现，先检查符号已有调用者和 Cargo 模块声明，再选择拟增路径。
3. 对照同步清单更新实际变更的说明和索引，按下方命令验证。

## 验证

运行目录 `/Users/Shared/work/dir/data/codes/astersql-tidb`。Go 源码与构建元数据复核：

    git diff -M --name-status cf7274314825133a6e2411f4b13d76f10d482663 7edadccc73e0c623916dad6004006f503afc9e2e
    git diff -M --unified=8 cf7274314825133a6e2411f4b13d76f10d482663 7edadccc73e0c623916dad6004006f503afc9e2e

Rust 使用下列实际 Cargo 目标；默认 feature，如目标另有要求则命令显式传入。拟补过滤名应在实现阶段完成挂载。若采用其他等价的既有测试，记录替代的确切名称与理由。

清单 `pkg/parser/ast/Cargo.toml`。

    cargo test --locked -j 1 --manifest-path pkg/parser/ast/Cargo.toml -p astersql-parser-ast --lib -- test_functions_commit_7edadcc

清单 `pkg/parser/mysql/Cargo.toml`。

    cargo test --locked -j 1 --manifest-path pkg/parser/mysql/Cargo.toml -p astersql-parser-mysql --lib -- TestGISErrors

涉及 SQL 基准夹具。在已有 PD/TiKV 的测试环境中使用共享槽位产物并逐案比对实际结果；失败时先区分该来源差异与后续用例。

    RUST_TIDB_SERVER_BIN="$CARGO_TARGET_DIR/debug/astersql-cmd-tidb-server" bash tests/integrationtest/run-rust-tests.sh -t geometry_function_names

验收时逐个点名有效测试及其结果；全部 ignored 或零匹配须修正过滤或接线。说明与清单按 plan.md 检查真实路径、章节、唯一链接、分组排序、勾选及总数。纯元数据卡记录树或命令差异，不以测试数量替代对应证据。

## 完成

覆盖记录全部有当前证据后按 plan.md 收尾。报告实际 Rust、测试、文档和依赖变更，提交前检查仅含本任务内容。

## Go 到 Rust 覆盖记录

以下是执行记录的起点。每个 Δ 的细项以上面的 hunk 分组和原用例为准；执行时填入实际入口、已有/修复/已替代、输入与期望、实测结果及命令退出码。

| Go 项 | Rust 入口或归属 | 执行证据 |
| --- | --- | --- |
| Δ1 | `pkg/parser/ast/functions.rs` | 待核验 |
| Δ2 | `pkg/parser/mysql/BUILD.bazel` 的消费/归属检查 | 待核验 |
| Δ3 | `pkg/parser/mysql/errcode.rs` | 待核验 |
| Δ4 | `pkg/parser/mysql/errname.rs` | 待核验 |
| Δ5 | `pkg/parser/mysql/error_test.rs` | 待核验 |
| Δ6 | `pkg/parser/mysql/state.rs` | 待核验 |
| Δ7 | `tests/integrationtest/r/geometry_function_names.result` 的消费/归属检查 | 待核验 |
| Δ8 | `tests/integrationtest/t/geometry_function_names.test` 的消费/归属检查 | 待核验 |

## 范围外建议

记录独立的历史差异及后继 SHA；未发现时留空。

## Progress（进度）

- [ ] 获取基线与现状证据。
- [ ] 完成本提交逐项对照与适用交付检查。

## Surprises & Discoveries（发现）

规划阶段未运行行为验证。

## Decision Log（决策）

按本卡指定的来源父树确定增量；执行期变更落点和原因记于此。

## Outcomes & Retrospective（结果）

待执行。
