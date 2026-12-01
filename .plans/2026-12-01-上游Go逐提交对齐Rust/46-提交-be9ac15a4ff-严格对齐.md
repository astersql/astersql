# 任务 46 · be9ac15a4ff 严格对齐 Rust

冲突替换分页在当前页无实际变更时继续翻页。

状态：未开始

批次：【批次 1】　依赖批次：无

来源提交 `be9ac15a4ffeb53032598f518633f3bfe5df5e3f`，父提交 `fbf898eff05225d473af537f55c0532c441b582a`。

原始标题：lightning: continue replace conflict pagination across effect-free pages (#71185)

预计会话范围为这一条来源提交的增量，共 3 个路径变更。执行前阅读 [公共执行规则](plan.md)。

## 提交对齐范围硬约束

对每项实现标记下方的 Δ 编号；局部接线需给出缺少它时无法观察本提交行为的原因。只移植本次差异和原测试意图。已等价的分支记录当前证据。

## 文件

以下路径取自来源提交，与第一父比较。R 同时列出迁移前后位置。Rust 文件、同目录说明及 Cargo 入口分别列在后面的同步清单和验证命令中。

| 编号 | Git | 来源路径 | Rust 候选或核查点 |
| --- | --- | --- | --- |
| Δ1 | M | `lightning/pkg/errormanager/BUILD.bazel` | 核查依赖、生成链或目标声明 |
| Δ2 | M | `lightning/pkg/errormanager/errormanager.go` | `lightning/pkg/errormanager/errormanager.rs` |
| Δ3 | M | `lightning/pkg/errormanager/errormanager_test.go` | `lightning/pkg/errormanager/errormanager_test.rs` |

## 上下文

从「冲突替换分页在当前页无实际变更时继续翻页」的实际调用路径开始，按下方 Δ 将各处分支和验证关联到同一来源 SHA。
本卡可从规划基线独立开始。

## Go 变更定位清单

行号对应来源父树与提交树，以 `−旧起点,行数 / +新起点,行数` 表示；省略行数为一行。每项回到该 SHA 的完整差异审核。

- Δ1　`lightning/pkg/errormanager/BUILD.bazel`　-43/+43

**Δ2　`lightning/pkg/errormanager/errormanager.go`**

- `包声明、导入或声明块`　-188/+188
- `ReplaceConflictKeys`　-529,0/+530,2, -575,0/+578, -576,0/+580, -676/+680, -678,0/+683,5, -710/+718,0, -775,0/+784, -777,0/+787, -882/+892, -884,0/+895,4, -888/+901,0, -920/+933

**Δ3　`lightning/pkg/errormanager/errormanager_test.go`**

- `包声明、导入或声明块`　-21,0/+22
- `TestReplaceConflictEmptyEffectPage`　-38,0/+40,68

## Rust 说明文档同步清单

对照规划基线逐文件判定。A 为拟新增，M 为确认有差异时修改，D/R 先核对仍保留的行为及消费者。排除项仍需接线和测试，可复用其他已证实的入口并在本卡修正落点。

| 动作 | Rust 路径 | 对应说明 / manifest | 归属或已定位符号 |
| --- | --- | --- | --- |
| M | `lightning/pkg/errormanager/errormanager.rs`（现有） | 更新 `lightning/pkg/errormanager/errormanager.rs.md`；已有条目，计数不变 | `ReplaceConflictKeys` |
| 排除 | `lightning/pkg/errormanager/errormanager_test.rs`（现有） | 独立测试或测试支持，无需说明条目 | `lightning/pkg/errormanager/errormanager_test.go` |

## 测试计划

验收行为：冲突替换分页在当前页无实际变更时继续翻页。
先核对原用例的准备数据、输入、返回/错误及最终状态。下表的“已有”仅说明函数存在；断言缺分支时先补红灯。拟补的测试名供执行期接入，优先扩充已证明能覆盖该场景的既有用例。

| 独立 Rust 文件 | 已有过滤名 | 拟补过滤名 |
| --- | --- | --- |
| `lightning/pkg/errormanager/errormanager_test.rs` | — | `TestReplaceConflictEmptyEffectPage` |

- Δ3 原用例 `TestReplaceConflictEmptyEffectPage`。断言取样 `require.NoError(t, err)`、`require.NoError(t, mock.ExpectationsWereMet())`、`require.ErrorIs(t, err, nextPageErr)`。

## 步骤

1. 阅读父提交差异与定位清单，先核实后继提交和当前分支的保留行为。
2. 以本卡的独立测试覆盖变更前后的可观察差异，手动核对每个 Δ 的条件与结果。按文件清单接入所需的最小实现，先检查符号已有调用者和 Cargo 模块声明，再选择拟增路径。
3. 对照同步清单更新实际变更的说明和索引，按下方命令验证。

## 验证

运行目录 `/Users/Shared/work/dir/data/codes/astersql-tidb`。Go 源码与构建元数据复核：

    git diff -M --name-status fbf898eff05225d473af537f55c0532c441b582a be9ac15a4ffeb53032598f518633f3bfe5df5e3f
    git diff -M --unified=8 fbf898eff05225d473af537f55c0532c441b582a be9ac15a4ffeb53032598f518633f3bfe5df5e3f

Rust 使用下列实际 Cargo 目标；默认 feature，如目标另有要求则命令显式传入。拟补过滤名应在实现阶段完成挂载。若采用其他等价的既有测试，记录替代的确切名称与理由。

清单 `lightning/pkg/errormanager/Cargo.toml`。

    cargo test --locked -j 1 --manifest-path lightning/pkg/errormanager/Cargo.toml -p astersql-lightning-pkg-errormanager --lib -- TestReplaceConflictEmptyEffectPage

验收时逐个点名有效测试及其结果；全部 ignored 或零匹配须修正过滤或接线。说明与清单按 plan.md 检查真实路径、章节、唯一链接、分组排序、勾选及总数。纯元数据卡记录树或命令差异，不以测试数量替代对应证据。

## 完成

覆盖记录全部有当前证据后按 plan.md 收尾。报告实际 Rust、测试、文档和依赖变更，提交前检查仅含本任务内容。

## Go 到 Rust 覆盖记录

以下是执行记录的起点。每个 Δ 的细项以上面的 hunk 分组和原用例为准；执行时填入实际入口、已有/修复/已替代、输入与期望、实测结果及命令退出码。

| Go 项 | Rust 入口或归属 | 执行证据 |
| --- | --- | --- |
| Δ1 | `lightning/pkg/errormanager/BUILD.bazel` 的消费/归属检查 | 待核验 |
| Δ2 | `lightning/pkg/errormanager/errormanager.rs` | 待核验 |
| Δ3 | `lightning/pkg/errormanager/errormanager_test.rs` | 待核验 |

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
