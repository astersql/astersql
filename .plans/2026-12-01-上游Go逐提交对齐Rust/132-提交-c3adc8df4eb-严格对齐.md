# 任务 132 · c3adc8df4eb 严格对齐 Rust

核对 CodeRabbit 审批设置及其配置归属。

状态：未开始

批次：【批次 1】　依赖批次：无

来源提交 `c3adc8df4eb5dcab1aa72e1ebf7f2312d58fe774`，父提交 `f01fb0ab6d425597fa5711c1088a64a4bbeff28b`。

原始标题：*: disable coderabbit's approval (#73082)

预计会话范围为这一条来源提交的增量，共 2 个路径变更。执行前阅读 [公共执行规则](plan.md)。

## 提交对齐范围硬约束

对每项实现标记下方的 Δ 编号；局部接线需给出缺少它时无法观察本提交行为的原因。只移植本次差异和原测试意图。已等价的分支记录当前证据。

## 文件

以下路径取自来源提交，与第一父比较。R 同时列出迁移前后位置。Rust 文件、同目录说明及 Cargo 入口分别列在后面的同步清单和验证命令中。

| 编号 | Git | 来源路径 | Rust 候选或核查点 |
| --- | --- | --- | --- |
| Δ1 | A | `.coderabbit.yaml` | 核对该配置、资料或工具的现存消费 |
| Δ2 | M | `.github/licenserc.yml` | 当前归档 `.github-bak/licenserc.yml` |

## 上下文

CodeRabbit 审批字段先调整，后续任务 180 移除该配置。核对许可清单的独立变更以及 astersql 的归档路径。
本卡可从规划基线独立开始。

后续提交与路径去向：

- `fd5a6b0060bcf42cbbb946c284eb4204848cde1b`　后续删除 .coderabbit.yaml；保留许可清单的独立差异，核对终点树
- `fd5a6b0060bcf42cbbb946c284eb4204848cde1b`　.coderabbit.yaml 后续移除，核对调用方及保留行为

## Go 变更定位清单

行号对应来源父树与提交树，以 `−旧起点,行数 / +新起点,行数` 表示；省略行数为一行。每项回到该 SHA 的完整差异审核。

- Δ1　`.coderabbit.yaml`　-0,0/+1,3
- Δ2　`.github/licenserc.yml`　-12,0/+13

## Rust 说明文档同步清单

对照规划基线逐文件判定。A 为拟新增，M 为确认有差异时修改，D/R 先核对仍保留的行为及消费者。排除项仍需接线和测试，可复用其他已证实的入口并在本卡修正落点。

| 动作 | Rust 路径 | 对应说明 / manifest | 归属或已定位符号 |
| --- | --- | --- | --- |
| 不变 | 本卡无独立生产源码写入 | `docs/docs-manifest.md` 预期净增减 0 | CodeRabbit 审批字段先调整，后续任务 180 移除该配置。核对许可清单的独立变更以及 astersql 的归档路径。 |

## 测试计划

验收行为：核对 CodeRabbit 审批设置及其配置归属。

核对本卡专属检查与源码去向，并记录实际观察。只有证实 Rust 行为受影响时才增加相应的行为验证。

## 步骤

1. 阅读父提交差异与定位清单，先核实后继提交和当前分支的保留行为。
2. CodeRabbit 审批字段先调整，后续任务 180 移除该配置。核对许可清单的独立变更以及 astersql 的归档路径。
3. 记录本卡验证证据及 Rust 写入结论。

## 验证

运行目录 `/Users/Shared/work/dir/data/codes/astersql-tidb`。Go 源码与构建元数据复核：

    git diff -M --name-status f01fb0ab6d425597fa5711c1088a64a4bbeff28b c3adc8df4eb5dcab1aa72e1ebf7f2312d58fe774
    git diff -M --unified=8 f01fb0ab6d425597fa5711c1088a64a4bbeff28b c3adc8df4eb5dcab1aa72e1ebf7f2312d58fe774

专属检查：

    git diff f01fb0ab6d425597fa5711c1088a64a4bbeff28b c3adc8df4eb5dcab1aa72e1ebf7f2312d58fe774 -- .coderabbit.yaml .github/licenserc.yml
    git log --oneline c3adc8df4eb5dcab1aa72e1ebf7f2312d58fe774..028dc9008d2b7c0c5e11fb18bb2b3bd4e69fb3a8 -- .coderabbit.yaml

验收时逐个点名有效测试及其结果；全部 ignored 或零匹配须修正过滤或接线。说明与清单按 plan.md 检查真实路径、章节、唯一链接、分组排序、勾选及总数。纯元数据卡记录树或命令差异，不以测试数量替代对应证据。

## 完成

覆盖记录全部有当前证据后按 plan.md 收尾。报告实际 Rust、测试、文档和依赖变更，提交前检查仅含本任务内容。

## Go 到 Rust 覆盖记录

以下是执行记录的起点。每个 Δ 的细项以上面的 hunk 分组和原用例为准；执行时填入实际入口、已有/修复/已替代、输入与期望、实测结果及命令退出码。

| Go 项 | Rust 入口或归属 | 执行证据 |
| --- | --- | --- |
| Δ1 | `.coderabbit.yaml` 的消费/归属检查 | 待核验 |
| Δ2 | `.github/licenserc.yml` 的消费/归属检查 | 待核验 |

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
