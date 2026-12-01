# 任务 41 · d85afde3fd9 严格对齐 Rust

使用 TiFlash 上报的连接行数计算 MPP Join RU。

状态：未开始

批次：【批次 6】　依赖批次：5

来源提交 `d85afde3fd9c9edfa9adb7d2578c2f508dbadd05`，父提交 `95c89143eb1fcda2d2ef1050b906db2c4a71ff25`。

原始标题：executor: use TiFlash joined rows for MPP join RU (#72597)

预计会话范围为这一条来源提交的增量，共 8 个路径变更。执行前阅读 [公共执行规则](plan.md)。

## 提交对齐范围硬约束

对每项实现标记下方的 Δ 编号；局部接线需给出缺少它时无法观察本提交行为的原因。只移植本次差异和原测试意图。已等价的分支记录当前证据。

## 文件

以下路径取自来源提交，与第一父比较。R 同时列出迁移前后位置。Rust 文件、同目录说明及 Cargo 入口分别列在后面的同步清单和验证命令中。

| 编号 | Git | 来源路径 | Rust 候选或核查点 |
| --- | --- | --- | --- |
| Δ1 | M | `DEPS.bzl` | 核查依赖、生成链或目标声明 |
| Δ2 | M | `go.mod` | 核查依赖、生成链或目标声明 |
| Δ3 | M | `go.sum` | 核查依赖、生成链或目标声明 |
| Δ4 | M | `pkg/executor/statement_ru_mpp_test.go` | `pkg/executor/statement_ru_mpp_test.rs` |
| Δ5 | M | `pkg/executor/statement_ru_plan_walk.go` | `pkg/executor/statement_ru_plan_walk.rs` |
| Δ6 | M | `pkg/resourcegroup/ruv2/model.go` | `pkg/resourcegroup/ruv2/model.rs` |
| Δ7 | M | `pkg/util/execdetails/tiflash_execution_units.go` | `pkg/util/execdetails/tiflash_execution_units.rs` |
| Δ8 | M | `pkg/util/execdetails/tiflash_execution_units_test.go` | `pkg/util/execdetails/tiflash_execution_units_test.rs` |

## 上下文

从「使用 TiFlash 上报的连接行数计算 MPP Join RU」的实际调用路径开始，按下方 Δ 将各处分支和验证关联到同一来源 SHA。

- 先完成任务 37（批次 5）。`pkg/executor/lib.rs`。

## Go 变更定位清单

行号对应来源父树与提交树，以 `−旧起点,行数 / +新起点,行数` 表示；省略行数为一行。每项回到该 SHA 的完整差异审核。

- Δ1　`DEPS.bzl`　-3843,2/+3843,2
- Δ2　`go.mod`　-110/+110
  本次模块声明包含 `github.com/pingcap/tipb v0.0.0-20261015020031-7adb3bb014c4`。

- Δ3　`go.sum`　-2211,2/+2211,2

**Δ4　`pkg/executor/statement_ru_mpp_test.go`**

- `TestStatementRUMPPPublication`　-174/+174, -179,0/+180, -187/+188, -191,2/+192,2, -197/+198, -200/+201
- `TestStatementRUMPPJoinRows`　-229,0/+231,50

**Δ5　`pkg/executor/statement_ru_plan_walk.go`**

- `calculateStatementRUPlanChildFirst`　-950/+950
- `包声明、导入或声明块`　-1057,2/+1057,2, -1062,5/+1062,5
- `collectStatementRUJoinUnits`　-1071/+1070,0, -1088,5/+1087,11, -1096,6/+1101, -1103/+1103

**Δ6　`pkg/resourcegroup/ruv2/model.go`**

- `StmtUnits`　-52,3/+52,4

**Δ7　`pkg/util/execdetails/tiflash_execution_units.go`**

- `包声明、导入或声明块`　-32,0/+33
- `TiFlashExecutionUnits`　-39,0/+41
- `tiFlashExecutionUnits`　-55,0/+58,4, -82/+88
- `merge`　-97,0/+104

**Δ8　`pkg/util/execdetails/tiflash_execution_units_test.go`**

- `TestTiFlashExecutionUnits`　-27/+27, -30,0/+31, -42,0/+44
- `TestTiFlashExecutionUnitsJoin`　-144,0/+147,39

## Rust 说明文档同步清单

对照规划基线逐文件判定。A 为拟新增，M 为确认有差异时修改，D/R 先核对仍保留的行为及消费者。排除项仍需接线和测试，可复用其他已证实的入口并在本卡修正落点。

| 动作 | Rust 路径 | 对应说明 / manifest | 归属或已定位符号 |
| --- | --- | --- | --- |
| 排除 | `pkg/executor/statement_ru_mpp_test.rs`（拟增落点） | 独立测试或测试支持，无需说明条目 | `pkg/executor/statement_ru_mpp_test.go` |
| M | `pkg/executor/statement_ru_plan_walk.rs`（现有） | 更新 `pkg/executor/statement_ru_plan_walk.rs.md`；已有条目，计数不变 | `calculate_statement_ru_plan_child_first, collect_statement_ru_join_units` |
| M | `pkg/resourcegroup/ruv2/model.rs`（现有） | 更新 `pkg/resourcegroup/ruv2/model.rs.md`；已有条目，计数不变 | `StmtUnits` |
| M | `pkg/util/execdetails/tiflash_execution_units.rs`（现有） | 更新 `pkg/util/execdetails/tiflash_execution_units.rs.md`；已有条目，计数不变 | `tiFlashExecutionUnits, merge` |
| 排除 | `pkg/util/execdetails/tiflash_execution_units_test.rs`（现有） | 独立测试或测试支持，无需说明条目 | `pkg/util/execdetails/tiflash_execution_units_test.go` |
| 排除 | `pkg/resourcegroup/ruv2/model_test.rs`（现有） | 独立测试或测试支持，无需说明条目 | `本包定向验证` |
| 排除 | `pkg/executor/lib.rs`（现有） | 模块装配或薄入口，无需说明条目 | `必要时声明模块 pkg/executor/statement_ru_mpp_test.rs` |

## 测试计划

验收行为：使用 TiFlash 上报的连接行数计算 MPP Join RU。
先核对原用例的准备数据、输入、返回/错误及最终状态。下表的“已有”仅说明函数存在；断言缺分支时先补红灯。拟补的测试名供执行期接入，优先扩充已证明能覆盖该场景的既有用例。

| 独立 Rust 文件 | 已有过滤名 | 拟补过滤名 |
| --- | --- | --- |
| `pkg/executor/statement_ru_mpp_test.rs` | — | `TestStatementRUMPPPublication`, `TestStatementRUMPPJoinRows` |
| `pkg/resourcegroup/ruv2/model_test.rs` | — | `test_stmt_units_commit_d85afde` |
| `pkg/util/execdetails/tiflash_execution_units_test.rs` | — | `TestTiFlashExecutionUnits`, `TestTiFlashExecutionUnitsJoin` |

- Δ4 原用例 `TestStatementRUMPPPublication`, `TestStatementRUMPPJoinRows`。断言取样 `require.Equal(t, float64(19+20*2), withResidual.units.CPUWork)`、`require.Equal(t, float64(20), withResidual.units.JoinOutputRows)`、`require.Equal(t, float64(20), finalized.units.JoinOutputRows)`。
- Δ8 原用例 `TestTiFlashExecutionUnits`, `TestTiFlashExecutionUnitsJoin`。断言取样 `require.Equal(t, uint64(24), units.JoinedRows)`、`require.True(t, found)`、`require.False(t, units.Invalid)`。

## 步骤

1. 阅读父提交差异与定位清单，先核实后继提交和当前分支的保留行为。
2. 以本卡的独立测试覆盖变更前后的可观察差异，手动核对每个 Δ 的条件与结果。按文件清单接入所需的最小实现，先检查符号已有调用者和 Cargo 模块声明，再选择拟增路径。
3. 对照同步清单更新实际变更的说明和索引，按下方命令验证。

## 验证

运行目录 `/Users/Shared/work/dir/data/codes/astersql-tidb`。Go 源码与构建元数据复核：

    git diff -M --name-status 95c89143eb1fcda2d2ef1050b906db2c4a71ff25 d85afde3fd9c9edfa9adb7d2578c2f508dbadd05
    git diff -M --unified=8 95c89143eb1fcda2d2ef1050b906db2c4a71ff25 d85afde3fd9c9edfa9adb7d2578c2f508dbadd05

Rust 使用下列实际 Cargo 目标；默认 feature，如目标另有要求则命令显式传入。拟补过滤名应在实现阶段完成挂载。若采用其他等价的既有测试，记录替代的确切名称与理由。

清单 `pkg/executor/Cargo.toml`。

    cargo test --locked -j 1 --manifest-path pkg/executor/Cargo.toml -p astersql-executor --lib -- TestStatementRUMPPPublication TestStatementRUMPPJoinRows

清单 `pkg/resourcegroup/Cargo.toml`。

    cargo test --locked -j 1 --manifest-path pkg/resourcegroup/Cargo.toml -p astersql-resourcegroup --lib -- test_stmt_units_commit_d85afde

清单 `pkg/util/execdetails/Cargo.toml`。

    cargo test --locked -j 1 --manifest-path pkg/util/execdetails/Cargo.toml -p astersql-util-execdetails --lib -- TestTiFlashExecutionUnits TestTiFlashExecutionUnitsJoin

验收时逐个点名有效测试及其结果；全部 ignored 或零匹配须修正过滤或接线。说明与清单按 plan.md 检查真实路径、章节、唯一链接、分组排序、勾选及总数。纯元数据卡记录树或命令差异，不以测试数量替代对应证据。

## 完成

覆盖记录全部有当前证据后按 plan.md 收尾。报告实际 Rust、测试、文档和依赖变更，提交前检查仅含本任务内容。

## Go 到 Rust 覆盖记录

以下是执行记录的起点。每个 Δ 的细项以上面的 hunk 分组和原用例为准；执行时填入实际入口、已有/修复/已替代、输入与期望、实测结果及命令退出码。

| Go 项 | Rust 入口或归属 | 执行证据 |
| --- | --- | --- |
| Δ1 | `DEPS.bzl` 的消费/归属检查 | 待核验 |
| Δ2 | `go.mod` 的消费/归属检查 | 待核验 |
| Δ3 | `go.sum` 的消费/归属检查 | 待核验 |
| Δ4 | `pkg/executor/statement_ru_mpp_test.rs` | 待核验 |
| Δ5 | `pkg/executor/statement_ru_plan_walk.rs` | 待核验 |
| Δ6 | `pkg/resourcegroup/ruv2/model.rs` | 待核验 |
| Δ7 | `pkg/util/execdetails/tiflash_execution_units.rs` | 待核验 |
| Δ8 | `pkg/util/execdetails/tiflash_execution_units_test.rs` | 待核验 |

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
