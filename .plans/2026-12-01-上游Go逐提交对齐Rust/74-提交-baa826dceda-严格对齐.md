# 任务 74 · baa826dceda 严格对齐 Rust

require_secure_transport 开启时客户端证书仍按配置可选。

状态：未开始

批次：【批次 1】　依赖批次：无

来源提交 `baa826dceda18d6a4dcba18265a9e6a2242dc614`，父提交 `2f29996dd993dd9d3b142276a5f1b7cf52718a66`。

原始标题：server: keep client certificates optional with require_secure_transport (#69951)

预计会话范围为这一条来源提交的增量，共 3 个路径变更。执行前阅读 [公共执行规则](plan.md)。

## 提交对齐范围硬约束

对每项实现标记下方的 Δ 编号；局部接线需给出缺少它时无法观察本提交行为的原因。只移植本次差异和原测试意图。已等价的分支记录当前证据。

## 文件

以下路径取自来源提交，与第一父比较。R 同时列出迁移前后位置。Rust 文件、同目录说明及 Cargo 入口分别列在后面的同步清单和验证命令中。

| 编号 | Git | 来源路径 | Rust 候选或核查点 |
| --- | --- | --- | --- |
| Δ1 | M | `pkg/server/tests/tls/tls_test.go` | `pkg/server/tests/tls/tls_test.rs` |
| Δ2 | M | `pkg/util/BUILD.bazel` | 核查依赖、生成链或目标声明 |
| Δ3 | M | `pkg/util/misc.go` | `pkg/util/misc.rs` |

## 上下文

从「require_secure_transport 开启时客户端证书仍按配置可选」的实际调用路径开始，按下方 Δ 将各处分支和验证关联到同一来源 SHA。
本卡可从规划基线独立开始。

## Go 变更定位清单

行号对应来源父树与提交树，以 `−旧起点,行数 / +新起点,行数` 表示；省略行数为一行。每项回到该 SHA 的完整差异审核。

**Δ1　`pkg/server/tests/tls/tls_test.go`**

- `TestTLSVerify`　-327,0/+328,9

- Δ2　`pkg/util/BUILD.bazel`　-44/+43,0

**Δ3　`pkg/util/misc.go`**

- `包声明、导入或声明块`　-54/+53,0
- `LoadTLSCertificates`　-412,2/+410,0, -434,3/+430,0, -448,5/+442

## Rust 说明文档同步清单

对照规划基线逐文件判定。A 为拟新增，M 为确认有差异时修改，D/R 先核对仍保留的行为及消费者。排除项仍需接线和测试，可复用其他已证实的入口并在本卡修正落点。

| 动作 | Rust 路径 | 对应说明 / manifest | 归属或已定位符号 |
| --- | --- | --- | --- |
| 排除 | `pkg/server/tests/tls/tls_test.rs`（现有） | 独立测试或测试支持，无需说明条目 | `test_tls_verify` |
| M | `pkg/util/misc.rs`（现有） | 更新 `pkg/util/misc.rs.md`；已有条目，计数不变 | `LoadTLSCertificates` |
| 排除 | `pkg/util/misc_test.rs`（现有） | 独立测试或测试支持，无需说明条目 | `本包定向验证` |

## 测试计划

验收行为：require_secure_transport 开启时客户端证书仍按配置可选。
先核对原用例的准备数据、输入、返回/错误及最终状态。下表的“已有”仅说明函数存在；断言缺分支时先补红灯。拟补的测试名供执行期接入，优先扩充已证明能覆盖该场景的既有用例。

| 独立 Rust 文件 | 已有过滤名 | 拟补过滤名 |
| --- | --- | --- |
| `pkg/server/tests/tls/tls_test.rs` | `test_tls_verify` | — |
| `pkg/util/misc_test.rs` | — | `test_loadtls_certificates_commit_baa826d` |

- Δ1 原用例 `TestTLSVerify`。

## 步骤

1. 阅读父提交差异与定位清单，先核实后继提交和当前分支的保留行为。
2. 以本卡的独立测试覆盖变更前后的可观察差异，手动核对每个 Δ 的条件与结果。按文件清单接入所需的最小实现，先检查符号已有调用者和 Cargo 模块声明，再选择拟增路径。
3. 对照同步清单更新实际变更的说明和索引，按下方命令验证。

## 验证

运行目录 `/Users/Shared/work/dir/data/codes/astersql-tidb`。Go 源码与构建元数据复核：

    git diff -M --name-status 2f29996dd993dd9d3b142276a5f1b7cf52718a66 baa826dceda18d6a4dcba18265a9e6a2242dc614
    git diff -M --unified=8 2f29996dd993dd9d3b142276a5f1b7cf52718a66 baa826dceda18d6a4dcba18265a9e6a2242dc614

Rust 使用下列实际 Cargo 目标；默认 feature，如目标另有要求则命令显式传入。拟补过滤名应在实现阶段完成挂载。若采用其他等价的既有测试，记录替代的确切名称与理由。

清单 `pkg/server/tests/tls/Cargo.toml`。

    cargo test --locked -j 1 --manifest-path pkg/server/tests/tls/Cargo.toml -p astersql-server-tests-tls --lib -- test_tls_verify

清单 `pkg/util/Cargo.toml`。

    cargo test --locked -j 1 --manifest-path pkg/util/Cargo.toml -p astersql-util --lib -- test_loadtls_certificates_commit_baa826d

验收时逐个点名有效测试及其结果；全部 ignored 或零匹配须修正过滤或接线。说明与清单按 plan.md 检查真实路径、章节、唯一链接、分组排序、勾选及总数。纯元数据卡记录树或命令差异，不以测试数量替代对应证据。

## 完成

覆盖记录全部有当前证据后按 plan.md 收尾。报告实际 Rust、测试、文档和依赖变更，提交前检查仅含本任务内容。

## Go 到 Rust 覆盖记录

以下是执行记录的起点。每个 Δ 的细项以上面的 hunk 分组和原用例为准；执行时填入实际入口、已有/修复/已替代、输入与期望、实测结果及命令退出码。

| Go 项 | Rust 入口或归属 | 执行证据 |
| --- | --- | --- |
| Δ1 | `pkg/server/tests/tls/tls_test.rs` | 待核验 |
| Δ2 | `pkg/util/BUILD.bazel` 的消费/归属检查 | 待核验 |
| Δ3 | `pkg/util/misc.rs` | 待核验 |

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
