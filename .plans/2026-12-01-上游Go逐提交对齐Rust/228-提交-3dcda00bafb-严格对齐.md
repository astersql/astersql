# 任务 228 · 3dcda00bafb 严格对齐 Rust

协调跨键空间运行时的获取、释放和生命周期。

状态：未开始

批次：【批次 40】　依赖批次：1、23、34、39

来源提交 `3dcda00bafb5d304274651932e84b55c3cd38dfb`，父提交 `3a30ff206332f8f56cc88f0b885e985732a5351a`。

原始标题：domain: coordinate cross-keyspace runtime lifecycle and release (#73595)

预计会话范围为这一条来源提交的增量，共 15 个路径变更。执行前阅读 [公共执行规则](plan.md)。

## 提交对齐范围硬约束

对每项实现标记下方的 Δ 编号；局部接线需给出缺少它时无法观察本提交行为的原因。只移植本次差异和原测试意图。已等价的分支记录当前证据。

## 文件

以下路径取自来源提交，与第一父比较。R 同时列出迁移前后位置。Rust 文件、同目录说明及 Cargo 入口分别列在后面的同步清单和验证命令中。

| 编号 | Git | 来源路径 | Rust 候选或核查点 |
| --- | --- | --- | --- |
| Δ1 | M | `pkg/domain/crossks/BUILD.bazel` | 核查依赖、生成链或目标声明 |
| Δ2 | M | `pkg/domain/crossks/cross_ks.go` | `pkg/domain/crossks/cross_ks.rs` |
| Δ3 | M | `pkg/domain/crossks/cross_ks_internal_test.go` | `pkg/domain/crossks/cross_ks_internal_test.rs` |
| Δ4 | M | `pkg/domain/crossks/cross_ks_test.go` | `pkg/domain/crossks/cross_ks_test.rs` |
| Δ5 | M | `pkg/domain/crossks/export_test.go` | `pkg/domain/crossks/export_test.rs` |
| Δ6 | M | `pkg/domain/domain.go` | `pkg/domain/domain.rs` |
| Δ7 | M | `pkg/domain/serverinfo/syncer.go` | `pkg/domain/serverinfo/syncer.rs` |
| Δ8 | M | `pkg/domain/serverinfo/syncer_test.go` | `pkg/domain/serverinfo/syncer_test.rs` |
| Δ9 | M | `pkg/domain/sqlsvrapi/mock/ksruntime_mock.go` | `pkg/domain/sqlsvrapi/mock/ksruntime_mock.rs` |
| Δ10 | M | `pkg/domain/sqlsvrapi/server.go` | `pkg/domain/sqlsvrapi/server.rs` |
| Δ11 | M | `pkg/dxf/framework/dxfutil/util.go` | `pkg/dxf/framework/dxfutil/util.rs` |
| Δ12 | M | `pkg/dxf/framework/dxfutil/util_test.go` | `pkg/dxf/framework/dxfutil/util_test.rs` |
| Δ13 | M | `pkg/dxf/framework/scheduler/scheduler_manager_nokit_test.go` | `pkg/dxf/framework/scheduler/scheduler_manager_nokit_test.rs` |
| Δ14 | M | `pkg/dxf/framework/taskexecutor/manager_test.go` | `pkg/dxf/framework/taskexecutor/manager_test.rs` |
| Δ15 | M | `tests/realtikvtest/sessiontest/cross_ks_gc_test.go` | `tests/realtikvtest/sessiontest/cross_ks_gc_test.rs` |

## 上下文

从「协调跨键空间运行时的获取、释放和生命周期」的实际调用路径开始，按下方 Δ 将各处分支和验证关联到同一来源 SHA。

- 先完成任务 1（批次 1）。行为前置 · 给跨键空间运行时会话接入自动 ID 分配客户端和 MPP 服务器 ID、`pkg/domain/crossks/cross_ks.rs`、`pkg/domain/crossks/cross_ks_internal_test.rs`。
- 先完成任务 144（批次 23）。`pkg/domain/crossks/cross_ks_test.rs`。
- 先完成任务 201（批次 34）。`pkg/domain/serverinfo/syncer.rs`、`pkg/domain/serverinfo/syncer_test.rs`。
- 先完成任务 224（批次 39）。`pkg/domain/domain.rs`、`pkg/domain/domain_test.rs`。

后续提交与路径去向：

- `c6fe1f54aa554195333c7663739fd2d8303340f5`　获取运行时支持取消

## Go 变更定位清单

行号对应来源父树与提交树，以 `−旧起点,行数 / +新起点,行数` 表示；省略行数为一行。每项回到该 SHA 的完整差异审核。

- Δ1　`pkg/domain/crossks/BUILD.bazel`　-65/+65

**Δ2　`pkg/domain/crossks/cross_ks.go`**

- `errManagerClosed, runtimeState`　-62,0/+63,15
- `runtimeEntry`　-64/+79,6
- `visible, startClosing`　-68,0/+89,14
- `包声明、导入或声明块`　-69,0/+104,5, -203,0/+392,2
- `Manager`　-71/+109,0, -74/+112,5, -75,0/+118
- `GetAllKeyspace`　-90/+133,7
- `get, getWithoutLock`　-96,7/+145,2, -104/+148
- `GetOrCreate`　-111/+155, -115/+159,5, -118,4/+166
- `Acquire`　-144,4/+189, -151,8/+192,0, -162/+196
- `sessionManagerFactory, newInitializingEntry, entryLookup, lookupOrReserveEntry, getOrCreateRawEntry, getOrCreateEntryWithoutLock`　-182/+216,56
- `getOrCreateRawEntry, acquireEntry, removeEntry, publishEntry, getOrCreateEntryWithoutLock`　-186,2/+275,63
- `publishEntry`　-188,0/+339,5
- `finishInitializingEntry, initializeEntry, getOrCreateEntryWithoutLock`　-190/+345,26
- `initializeEntry, getOrCreateEntryWithoutLock`　-192/+372, -194/+374,2, -196,3/+377,4, -200,2/+382,8
- `createSessionManager`　-207/+397, -214/+404, -252/+442, -288/+478, -294/+484, -301/+491, -313/+503, -347,17/+537,3, -365,4/+541,3
- `releaseEntry, release`　-371,4/+546
- `releaseEntry`　-376,0/+549,17
- `release`　-378,2/+567,3, -382,4/+571,0
- `release, startClosingRuntime, closeRuntime, markEntryClosing, closeEntry`　-387,3/+573,52
- `claimIdleRuntime, sweepIdleRuntimes`　-415,8/+650, -424,5/+652,17
- `sweepIdleRuntimes`　-431,6/+670,0, -438/+672, -440,2/+674,2
- `closeKeyspaces, Close`　-445,2/+679
- `closeKeyspaces`　-448,0/+682,5
- `Close`　-450,2/+688,6, -453/+694,0
- `Release`　-483/+724, -485/+726
- `startWorkers, close`　-540/+781,22
- `close`　-547,0/+810,5

**Δ3　`pkg/domain/crossks/cross_ks_internal_test.go`**

- `包声明、导入或声明块`　-19,0/+20, -25,0/+27, -28,0/+31, -29,0/+33, -33,0/+38
- `runtimeHandleTestStore`　-39,0/+45,2
- `Close`　-47,0/+55,6
- `newRuntimeHandleTestManager`　-64/+77, -69,0/+83, -72,0/+87
- `TestAcquireRuntimeHandle`　-100/+115, -112/+127, -125/+140, -143,2/+158,2, -150,2/+165,2, -160/+175, -168,0/+184, -173,2/+189,2, -176,4/+192, -195/+208, -218/+231, -254,2/+267,2
- `TestEvictRuntime`　-276/+289, -284/+297, -292/+305, -297/+310, -300/+313,4, -306/+322, -319/+335, -323,2/+339,2, -328/+344, -335/+351, -346/+362
- `TestRuntimeHandleManagerCloseClosesAllEntriesRegardlessOfIdleTimeout`　-353/+369, -357,0/+374, -360,0/+378,8
- `awaitRuntimeTestResult, closeRuntimeTestManager, runRuntimeTestTask, TestEagerRuntimeRelease, TestRuntimeShutdownDuringInitialization, TestRuntimeRetiresBeforeStoreClose, TestRuntimeKeyspacesProgressIndependently, TestRuntimeSweepLeavesUnvisitedEntriesAvailable, TestRuntimeStartupBarrier, TestRuntimeInitializationFailureWakesWaiters`　-390,0/+416,672

**Δ4　`pkg/domain/crossks/cross_ks_test.go`**

- `TestDomainAcquireKSRuntimeHandle`　-422/+422, -479/+479, -587,0/+588,22
- `alterTableModeInKeyspaceForTest`　-780/+802

**Δ5　`pkg/domain/crossks/export_test.go`**

- `CloseKS`　-26,6/+26

**Δ6　`pkg/domain/domain.go`**

- `Start`　-862/+862

**Δ7　`pkg/domain/serverinfo/syncer.go`**

- `ServerInfoSyncLoop`　-395/+395, -414/+414

**Δ8　`pkg/domain/serverinfo/syncer_test.go`**

- `TestStatusEndpointClaim, blockingGrantLease, Grant`　-733,0/+734,61

**Δ9　`pkg/domain/sqlsvrapi/mock/ksruntime_mock.go`**

- `Release`　-65/+65, -67/+67, -71/+71, -73/+73

**Δ10　`pkg/domain/sqlsvrapi/server.go`**

- `包声明、导入或声明块`　-48/+48,2
- `KSRuntimeHandle`　-51,5/+52,4

**Δ11　`pkg/dxf/framework/dxfutil/util.go`**

- `releaseTaskRuntime`　-61/+61

**Δ12　`pkg/dxf/framework/dxfutil/util_test.go`**

- `TestAcquireTaskRuntime`　-110/+110

**Δ13　`pkg/dxf/framework/scheduler/scheduler_manager_nokit_test.go`**

- `expectRuntimeAcquiredAndReleased`　-824/+824

**Δ14　`pkg/dxf/framework/taskexecutor/manager_test.go`**

- `expectRuntimeAcquiredAndReleased`　-248/+248
- `TestStartTaskExecutorResolveTaskRuntimeFromTaskKeyspace`　-682/+682

**Δ15　`tests/realtikvtest/sessiontest/cross_ks_gc_test.go`**

- `TestCrossKSRuntimeGCLoopStartedBySystemDomain`　-57/+57

## Rust 说明文档同步清单

对照规划基线逐文件判定。A 为拟新增，M 为确认有差异时修改，D/R 先核对仍保留的行为及消费者。排除项仍需接线和测试，可复用其他已证实的入口并在本卡修正落点。

| 动作 | Rust 路径 | 对应说明 / manifest | 归属或已定位符号 |
| --- | --- | --- | --- |
| M | `pkg/domain/crossks/cross_ks.rs`（现有） | 更新 `pkg/domain/crossks/cross_ks.rs.md`；已有条目，计数不变 | `RuntimeEntry, Manager, get, get_or_create, acquire` |
| 排除 | `pkg/domain/crossks/cross_ks_internal_test.rs`（现有） | 独立测试或测试支持，无需说明条目 | `close, test_runtime_handle_manager_close_closes_all_entries_regardless_of_idle_timeout` |
| 排除 | `pkg/domain/crossks/cross_ks_test.rs`（现有） | 独立测试或测试支持，无需说明条目 | `test_domain_acquire_ks_runtime_handle` |
| 排除 | `pkg/domain/crossks/export_test.rs`（现有） | 独立测试或测试支持，无需说明条目 | `pkg/domain/crossks/export_test.go` |
| M | `pkg/domain/domain.rs`（现有） | 更新 `pkg/domain/domain.rs.md`；已有条目，计数不变 | `start` |
| M | `pkg/domain/serverinfo/syncer.rs`（现有） | 更新 `pkg/domain/serverinfo/syncer.rs.md`；已有条目，计数不变 | `ServerInfoSyncLoop` |
| 排除 | `pkg/domain/serverinfo/syncer_test.rs`（现有） | 独立测试或测试支持，无需说明条目 | `pkg/domain/serverinfo/syncer_test.go` |
| M | `pkg/domain/sqlsvrapi/mock/ksruntime_mock.rs`（现有） | 更新 `pkg/domain/sqlsvrapi/mock/ksruntime_mock.rs.md`；已有条目，计数不变 | `Release` |
| M | `pkg/domain/sqlsvrapi/server.rs`（现有） | 更新 `pkg/domain/sqlsvrapi/server.rs.md`；已有条目，计数不变 | `KSRuntimeHandle` |
| M | `pkg/dxf/framework/dxfutil/util.rs`（现有） | 更新 `pkg/dxf/framework/dxfutil/util.rs.md`；已有条目，计数不变 | `releaseTaskRuntime` |
| 排除 | `pkg/dxf/framework/dxfutil/util_test.rs`（现有） | 独立测试或测试支持，无需说明条目 | `test_acquire_task_runtime` |
| 排除 | `pkg/dxf/framework/scheduler/scheduler_manager_nokit_test.rs`（现有） | 独立测试或测试支持，无需说明条目 | `pkg/dxf/framework/scheduler/scheduler_manager_nokit_test.go` |
| 排除 | `pkg/dxf/framework/taskexecutor/manager_test.rs`（现有） | 独立测试或测试支持，无需说明条目 | `pkg/dxf/framework/taskexecutor/manager_test.go` |
| 排除 | `tests/realtikvtest/sessiontest/cross_ks_gc_test.rs`（现有） | 独立测试或测试支持，无需说明条目 | `tests/realtikvtest/sessiontest/cross_ks_gc_test.go` |
| 排除 | `pkg/domain/domain_test.rs`（现有） | 独立测试或测试支持，无需说明条目 | `本包定向验证` |
| 排除 | `pkg/domain/sqlsvrapi/mock/ksruntime_mock_test.rs`（拟增落点） | 独立测试或测试支持，无需说明条目 | `本包定向验证` |
| 排除 | `pkg/domain/sqlsvrapi/server_test.rs`（拟增落点） | 独立测试或测试支持，无需说明条目 | `本包定向验证` |
| 排除 | `pkg/domain/sqlsvrapi/mock/lib.rs`（现有） | 模块装配或薄入口，无需说明条目 | `必要时声明模块 pkg/domain/sqlsvrapi/mock/ksruntime_mock_test.rs` |
| 排除 | `pkg/domain/sqlsvrapi/lib.rs`（现有） | 模块装配或薄入口，无需说明条目 | `必要时声明模块 pkg/domain/sqlsvrapi/server_test.rs` |

## 测试计划

验收行为：协调跨键空间运行时的获取、释放和生命周期。
先核对原用例的准备数据、输入、返回/错误及最终状态。下表的“已有”仅说明函数存在；断言缺分支时先补红灯。拟补的测试名供执行期接入，优先扩充已证明能覆盖该场景的既有用例。

| 独立 Rust 文件 | 已有过滤名 | 拟补过滤名 |
| --- | --- | --- |
| `pkg/domain/crossks/cross_ks_internal_test.rs` | `test_runtime_handle_manager_close_closes_all_entries_regardless_of_idle_timeout` | `TestAcquireRuntimeHandle`, `TestEvictRuntime`, `TestEagerRuntimeRelease`, `TestRuntimeShutdownDuringInitialization`, `TestRuntimeRetiresBeforeStoreClose`, `TestRuntimeKeyspacesProgressIndependently`, `TestRuntimeSweepLeavesUnvisitedEntriesAvailable`, `TestRuntimeStartupBarrier`, `TestRuntimeInitializationFailureWakesWaiters` |
| `pkg/domain/crossks/cross_ks_test.rs` | `test_domain_acquire_ks_runtime_handle` | — |
| `pkg/domain/domain_test.rs` | — | `test_start_commit_3dcda00` |
| `pkg/domain/serverinfo/syncer_test.rs` | — | `TestStatusEndpointClaim` |
| `pkg/domain/sqlsvrapi/mock/ksruntime_mock_test.rs` | — | `test_release_commit_3dcda00` |
| `pkg/domain/sqlsvrapi/server_test.rs` | — | `test_ks_runtime_handle_commit_3dcda00` |
| `pkg/dxf/framework/dxfutil/util_test.rs` | `test_acquire_task_runtime` | — |
| `pkg/dxf/framework/scheduler/scheduler_manager_nokit_test.rs` | — | `test_expect_runtime_acquired_and_released_commit_3dcda00` |
| `pkg/dxf/framework/taskexecutor/manager_test.rs` | — | `TestStartTaskExecutorResolveTaskRuntimeFromTaskKeyspace` |
| `tests/realtikvtest/sessiontest/cross_ks_gc_test.rs` | — | `TestCrossKSRuntimeGCLoopStartedBySystemDomain` |

- Δ3 原用例 `TestAcquireRuntimeHandle`, `TestEvictRuntime`, `TestRuntimeHandleManagerCloseClosesAllEntriesRegardlessOfIdleTimeout`, `TestEagerRuntimeRelease`, `TestRuntimeShutdownDuringInitialization`, `TestRuntimeRetiresBeforeStoreClose`, `TestRuntimeKeyspacesProgressIndependently`, `TestRuntimeSweepLeavesUnvisitedEntriesAvailable`, `TestRuntimeStartupBarrier`, `TestRuntimeInitializationFailureWakesWaiters`；子场景 `startup session factory can reenter during eager release`, `worker can begin lookup after eager teardown cancellation`, `final release closes immediately and once`, `eager release leaves a shared runtime available for reuse`, `stale release cannot remove a replacement holder`, `eager release and repeated shutdown close once without holding mutex`。断言取样 `require.NoError(t, err)`、`require.NoError(t, result.err)`、`require.Empty(t, mgr.GetAllKeyspace())`。
- Δ4 原用例 `TestDomainAcquireKSRuntimeHandle`；子场景 `job check and ordinary holder share a runtime`。断言取样 `require.NoError(t, err)`、`require.Len(t, rows, 1)`、`require.True(t, exists, "the ordinary holder still needs the runtime")`。
- Δ8 原用例 `TestStatusEndpointClaim`；子场景 `server info sync loop cancels an in-flight restart`。断言取样 `require.NoError(t, err)`、`require.NoError(t, syncer.NewSessionAndStoreServerInfo(loopCtx))`。
- Δ12 原用例 `TestAcquireTaskRuntime`。
- Δ14 原用例 `TestStartTaskExecutorResolveTaskRuntimeFromTaskKeyspace`。
- Δ15 原用例 `TestCrossKSRuntimeGCLoopStartedBySystemDomain`。

## 步骤

1. 阅读父提交差异与定位清单，先核实后继提交和当前分支的保留行为。
2. 以本卡的独立测试覆盖变更前后的可观察差异，手动核对每个 Δ 的条件与结果。按文件清单接入所需的最小实现，先检查符号已有调用者和 Cargo 模块声明，再选择拟增路径。
3. 对照同步清单更新实际变更的说明和索引，按下方命令验证。

## 验证

运行目录 `/Users/Shared/work/dir/data/codes/astersql-tidb`。Go 源码与构建元数据复核：

    git diff -M --name-status 3a30ff206332f8f56cc88f0b885e985732a5351a 3dcda00bafb5d304274651932e84b55c3cd38dfb
    git diff -M --unified=8 3a30ff206332f8f56cc88f0b885e985732a5351a 3dcda00bafb5d304274651932e84b55c3cd38dfb

Rust 使用下列实际 Cargo 目标；默认 feature，如目标另有要求则命令显式传入。拟补过滤名应在实现阶段完成挂载。若采用其他等价的既有测试，记录替代的确切名称与理由。

清单 `pkg/domain/crossks/Cargo.toml`。

    cargo test --locked -j 1 --manifest-path pkg/domain/crossks/Cargo.toml -p astersql-domain-crossks --lib -- TestAcquireRuntimeHandle TestEvictRuntime test_runtime_handle_manager_close_closes_all_entries_regardless_of_idle_timeout TestEagerRuntimeRelease TestRuntimeShutdownDuringInitialization TestRuntimeRetiresBeforeStoreClose TestRuntimeKeyspacesProgressIndependently TestRuntimeSweepLeavesUnvisitedEntriesAvailable TestRuntimeStartupBarrier TestRuntimeInitializationFailureWakesWaiters test_domain_acquire_ks_runtime_handle

清单 `pkg/domain/Cargo.toml`。

    cargo test --locked -j 1 --manifest-path pkg/domain/Cargo.toml -p astersql-domain --lib -- test_start_commit_3dcda00

清单 `pkg/domain/serverinfo/Cargo.toml`。

    cargo test --locked -j 1 --manifest-path pkg/domain/serverinfo/Cargo.toml -p astersql-domain-serverinfo --lib -- TestStatusEndpointClaim

清单 `pkg/domain/sqlsvrapi/mock/Cargo.toml`。

    cargo test --locked -j 1 --manifest-path pkg/domain/sqlsvrapi/mock/Cargo.toml -p astersql-domain-sqlsvrapi-mock --lib -- test_release_commit_3dcda00

清单 `pkg/domain/sqlsvrapi/Cargo.toml`。

    cargo test --locked -j 1 --manifest-path pkg/domain/sqlsvrapi/Cargo.toml -p astersql-domain-sqlsvrapi --lib -- test_ks_runtime_handle_commit_3dcda00

清单 `pkg/dxf/framework/dxfutil/Cargo.toml`。

    cargo test --locked -j 1 --manifest-path pkg/dxf/framework/dxfutil/Cargo.toml -p astersql-dxf-framework-dxfutil --lib -- test_acquire_task_runtime

清单 `pkg/dxf/framework/scheduler/Cargo.toml`。

    cargo test --locked -j 1 --manifest-path pkg/dxf/framework/scheduler/Cargo.toml -p astersql-dxf-framework-scheduler --lib -- test_expect_runtime_acquired_and_released_commit_3dcda00

清单 `pkg/dxf/framework/taskexecutor/Cargo.toml`。

    cargo test --locked -j 1 --manifest-path pkg/dxf/framework/taskexecutor/Cargo.toml -p astersql-dxf-framework-taskexecutor --lib -- TestStartTaskExecutorResolveTaskRuntimeFromTaskKeyspace

清单 `tests/realtikvtest/sessiontest/Cargo.toml`。

    cargo test --locked -j 1 --manifest-path tests/realtikvtest/sessiontest/Cargo.toml -p astersql-tests-realtikvtest-sessiontest --test cross_ks_gc_test -- TestCrossKSRuntimeGCLoopStartedBySystemDomain

验收时逐个点名有效测试及其结果；全部 ignored 或零匹配须修正过滤或接线。说明与清单按 plan.md 检查真实路径、章节、唯一链接、分组排序、勾选及总数。纯元数据卡记录树或命令差异，不以测试数量替代对应证据。

## 完成

覆盖记录全部有当前证据后按 plan.md 收尾。报告实际 Rust、测试、文档和依赖变更，提交前检查仅含本任务内容。

## Go 到 Rust 覆盖记录

以下是执行记录的起点。每个 Δ 的细项以上面的 hunk 分组和原用例为准；执行时填入实际入口、已有/修复/已替代、输入与期望、实测结果及命令退出码。

| Go 项 | Rust 入口或归属 | 执行证据 |
| --- | --- | --- |
| Δ1 | `pkg/domain/crossks/BUILD.bazel` 的消费/归属检查 | 待核验 |
| Δ2 | `pkg/domain/crossks/cross_ks.rs` | 待核验 |
| Δ3 | `pkg/domain/crossks/cross_ks_internal_test.rs` | 待核验 |
| Δ4 | `pkg/domain/crossks/cross_ks_test.rs` | 待核验 |
| Δ5 | `pkg/domain/crossks/export_test.rs` | 待核验 |
| Δ6 | `pkg/domain/domain.rs` | 待核验 |
| Δ7 | `pkg/domain/serverinfo/syncer.rs` | 待核验 |
| Δ8 | `pkg/domain/serverinfo/syncer_test.rs` | 待核验 |
| Δ9 | `pkg/domain/sqlsvrapi/mock/ksruntime_mock.rs` | 待核验 |
| Δ10 | `pkg/domain/sqlsvrapi/server.rs` | 待核验 |
| Δ11 | `pkg/dxf/framework/dxfutil/util.rs` | 待核验 |
| Δ12 | `pkg/dxf/framework/dxfutil/util_test.rs` | 待核验 |
| Δ13 | `pkg/dxf/framework/scheduler/scheduler_manager_nokit_test.rs` | 待核验 |
| Δ14 | `pkg/dxf/framework/taskexecutor/manager_test.rs` | 待核验 |
| Δ15 | `tests/realtikvtest/sessiontest/cross_ks_gc_test.rs` | 待核验 |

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
