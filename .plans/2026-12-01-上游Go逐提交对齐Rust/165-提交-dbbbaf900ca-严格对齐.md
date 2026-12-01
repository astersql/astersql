# 任务 165 · dbbbaf900ca 严格对齐 Rust

重复的表达式索引绑定到同一个隐藏生成列。

状态：未开始

批次：【批次 6】　依赖批次：2、5

来源提交 `dbbbaf900caba11c5c1ade60ad90e9e63d8c5eaf`，父提交 `3df946a1dec13cffccafd31b2620299ed45427ce`。

原始标题：planner: bind duplicate expression indexes to one hidden generated column (#70715)

预计会话范围为这一条来源提交的增量，共 6 个路径变更。执行前阅读 [公共执行规则](plan.md)。

## 提交对齐范围硬约束

对每项实现标记下方的 Δ 编号；局部接线需给出缺少它时无法观察本提交行为的原因。只移植本次差异和原测试意图。已等价的分支记录当前证据。

## 文件

以下路径取自来源提交，与第一父比较。R 同时列出迁移前后位置。Rust 文件、同目录说明及 Cargo 入口分别列在后面的同步清单和验证命令中。

| 编号 | Git | 来源路径 | Rust 候选或核查点 |
| --- | --- | --- | --- |
| Δ1 | M | `pkg/planner/core/exhaust_physical_plans.go` | `pkg/planner/core/exhaust_physical_plans.rs` |
| Δ2 | M | `pkg/planner/core/find_best_task.go` | `pkg/planner/core/find_best_task.rs` |
| Δ3 | M | `pkg/planner/core/integration_test.go` | `pkg/planner/core/integration_test.rs` |
| Δ4 | M | `pkg/planner/core/issuetest/BUILD.bazel` | 核查依赖、生成链或目标声明 |
| Δ5 | M | `pkg/planner/core/issuetest/planner_issue_test.go` | `pkg/planner/core/issuetest/planner_issue_test.rs` |
| Δ6 | M | `pkg/planner/core/rule_generate_column_substitute.go` | `pkg/planner/core/rule_generate_column_substitute.rs` |

## 上下文

从「重复的表达式索引绑定到同一个隐藏生成列」的实际调用路径开始，按下方 Δ 将各处分支和验证关联到同一来源 SHA。

- 先完成任务 102（批次 2）。`pkg/planner/core/integration_test.rs`。
- 先完成任务 103（批次 5）。`pkg/planner/core/find_best_task.rs`。

## Go 变更定位清单

行号对应来源父树与提交树，以 `−旧起点,行数 / +新起点,行数` 表示；省略行数为一行。每项回到该 SHA 的完整差异审核。

**Δ1　`pkg/planner/core/exhaust_physical_plans.go`**

- `buildDataSource2IndexScanByIndexJoinProp`　-725/+725,5
- `buildDataSource2TableScanByIndexJoinProp`　-776/+780, -797/+801,5

**Δ2　`pkg/planner/core/find_best_task.go`**

- `indexMergePathMatch`　-769,0/+770,7
- `candidatePath`　-775,0/+783,3, -784/+794
- `matchProperty`　-1119/+1129,3, -1128/+1140, -1132/+1144, -1136/+1148, -1138/+1150, -1143/+1155, -1148/+1160, -1150/+1162, -1158/+1170, -1205/+1217, -1225/+1237, -1227,0/+1240, -1232/+1245,11, -1233,0/+1257, -1275,2/+1299, -1279/+1302, -1282/+1305, -1290/+1313, -1295/+1318, -1298/+1321
- `matchPropForIndexMergeAlternatives`　-1479/+1502, -1510/+1533, -1517/+1540, -1521/+1544, -1524/+1547, -1526,2/+1549,2, -1541/+1564, -1545/+1568, -1547,0/+1571, -1549/+1573, -1551/+1575
- `isMatchPropForIndexMerge`　-1725/+1749, -1734/+1758, -1736,2/+1760,2
- `getTableCandidate`　-1747/+1771
- `getIndexCandidate`　-1756/+1780
- `convertToIndexMergeScan`　-2645,8/+2668,0, -2658/+2674, -2665,0/+2682,15, -2713/+2744,4
- `convertToIndexScan`　-2955/+2989,9, -2957/+2999

**Δ3　`pkg/planner/core/integration_test.go`**

- `TestVirtualExprPushDown`　-2300,0/+2301,3, -2303,4/+2306,4

- Δ4　`pkg/planner/core/issuetest/BUILD.bazel`　-13/+13

**Δ5　`pkg/planner/core/issuetest/planner_issue_test.go`**

- `包声明、导入或声明块`　-19,0/+20
- `TestDuplicateExpressionIndexOrdering, TestExpressionIndexMergeSort`　-993,0/+995,208

**Δ6　`pkg/planner/core/rule_generate_column_substitute.go`**

- `collectGenerateColumn`　-90/+90
- `addGenerateColumn`　-96,0/+97,24

## Rust 说明文档同步清单

对照规划基线逐文件判定。A 为拟新增，M 为确认有差异时修改，D/R 先核对仍保留的行为及消费者。排除项仍需接线和测试，可复用其他已证实的入口并在本卡修正落点。

| 动作 | Rust 路径 | 对应说明 / manifest | 归属或已定位符号 |
| --- | --- | --- | --- |
| M | `pkg/planner/core/exhaust_physical_plans.rs`（现有） | 更新 `pkg/planner/core/exhaust_physical_plans.rs.md`；已有条目，计数不变 | `buildDataSource2IndexScanByIndexJoinProp, buildDataSource2TableScanByIndexJoinProp` |
| M | `pkg/planner/core/find_best_task.rs`（现有） | 更新 `pkg/planner/core/find_best_task.rs.md`；已有条目，计数不变 | `candidatePath, matchProperty, matchPropForIndexMergeAlternatives, isMatchPropForIndexMerge, getTableCandidate` |
| 排除 | `pkg/planner/core/integration_test.rs`（现有） | 独立测试或测试支持，无需说明条目 | `test_virtual_expr_push_down` |
| 排除 | `pkg/planner/core/issuetest/planner_issue_test.rs`（现有） | 独立测试或测试支持，无需说明条目 | `pkg/planner/core/issuetest/planner_issue_test.go` |
| M | `pkg/planner/core/rule_generate_column_substitute.rs`（现有） | 更新 `pkg/planner/core/rule_generate_column_substitute.rs.md`；已有条目，计数不变 | `collectGenerateColumn` |

## 测试计划

验收行为：重复的表达式索引绑定到同一个隐藏生成列。
先核对原用例的准备数据、输入、返回/错误及最终状态。下表的“已有”仅说明函数存在；断言缺分支时先补红灯。拟补的测试名供执行期接入，优先扩充已证明能覆盖该场景的既有用例。

| 独立 Rust 文件 | 已有过滤名 | 拟补过滤名 |
| --- | --- | --- |
| `pkg/planner/core/integration_test.rs` | `test_virtual_expr_push_down` | — |
| `pkg/planner/core/issuetest/planner_issue_test.rs` | — | `TestDuplicateExpressionIndexOrdering`, `TestExpressionIndexMergeSort` |

- Δ3 原用例 `TestVirtualExprPushDown`。
- Δ5 原用例 `TestDuplicateExpressionIndexOrdering`, `TestExpressionIndexMergeSort`；子场景 `nullability`, `unionIndexMerge`, `prefixColumns`。断言取样 `require.Equal(t, c.index, orderingIndex(c.sql), "sql: %s", c.sql)`、`require.Equal(t, c.index, orderingIndex("/* issue:70708 */ "+c.sql))`、`require.Equal(t, want, tk.MustQuery(sql).Rows(), sql)`。

## 步骤

1. 阅读父提交差异与定位清单，先核实后继提交和当前分支的保留行为。
2. 以本卡的独立测试覆盖变更前后的可观察差异，手动核对每个 Δ 的条件与结果。按文件清单接入所需的最小实现，先检查符号已有调用者和 Cargo 模块声明，再选择拟增路径。
3. 对照同步清单更新实际变更的说明和索引，按下方命令验证。

## 验证

运行目录 `/Users/Shared/work/dir/data/codes/astersql-tidb`。Go 源码与构建元数据复核：

    git diff -M --name-status 3df946a1dec13cffccafd31b2620299ed45427ce dbbbaf900caba11c5c1ade60ad90e9e63d8c5eaf
    git diff -M --unified=8 3df946a1dec13cffccafd31b2620299ed45427ce dbbbaf900caba11c5c1ade60ad90e9e63d8c5eaf

Rust 使用下列实际 Cargo 目标；默认 feature，如目标另有要求则命令显式传入。拟补过滤名应在实现阶段完成挂载。若采用其他等价的既有测试，记录替代的确切名称与理由。

清单 `pkg/planner/core/Cargo.toml`。

    cargo test --locked -j 1 --manifest-path pkg/planner/core/Cargo.toml -p astersql-planner-core --lib -- test_virtual_expr_push_down

清单 `pkg/planner/core/issuetest/Cargo.toml`。

    cargo test --locked -j 1 --manifest-path pkg/planner/core/issuetest/Cargo.toml -p astersql-planner-core-issuetest --lib -- TestDuplicateExpressionIndexOrdering TestExpressionIndexMergeSort

验收时逐个点名有效测试及其结果；全部 ignored 或零匹配须修正过滤或接线。说明与清单按 plan.md 检查真实路径、章节、唯一链接、分组排序、勾选及总数。纯元数据卡记录树或命令差异，不以测试数量替代对应证据。

## 完成

覆盖记录全部有当前证据后按 plan.md 收尾。报告实际 Rust、测试、文档和依赖变更，提交前检查仅含本任务内容。

## Go 到 Rust 覆盖记录

以下是执行记录的起点。每个 Δ 的细项以上面的 hunk 分组和原用例为准；执行时填入实际入口、已有/修复/已替代、输入与期望、实测结果及命令退出码。

| Go 项 | Rust 入口或归属 | 执行证据 |
| --- | --- | --- |
| Δ1 | `pkg/planner/core/exhaust_physical_plans.rs` | 待核验 |
| Δ2 | `pkg/planner/core/find_best_task.rs` | 待核验 |
| Δ3 | `pkg/planner/core/integration_test.rs` | 待核验 |
| Δ4 | `pkg/planner/core/issuetest/BUILD.bazel` 的消费/归属检查 | 待核验 |
| Δ5 | `pkg/planner/core/issuetest/planner_issue_test.rs` | 待核验 |
| Δ6 | `pkg/planner/core/rule_generate_column_substitute.rs` | 待核验 |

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
