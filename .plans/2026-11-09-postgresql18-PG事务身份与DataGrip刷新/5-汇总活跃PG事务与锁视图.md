# 任务 5：汇总活跃PG事务与锁视图


批次：【批次 5】依赖批次 1,2,4。本计划按 1 → 2 → 3 → 4 → 5 → 6 → 7 → 8 串行，无并行批次。

状态：未开始

目的：从各 SQL 节点取得真实活跃 PG XID，使 pg_locks 和 age(xid) 与 txid_current 同源。

来源任务：[目录权限任务 59](../2026-10-29-postgresql18-目录权限可见性与内省链/59-DataGrip数据库模式刷新.md)；[目录上游任务 2](../2026-11-09-postgresql18-目录上游事实/2-目录行事务身份.md)的共享身份接口只实现一次。

预计会话范围：只完成本文件的行为、必要局部接线和聚焦验证。共享协议或故障语义仍无法满足时，在本任务记录阻塞。


## 文件


候选 `pkg/session/runtime/{transaction,control}.rs`、`pkg/domain/domain.rs`、`pkg/server/{conn,runtime,pg_catalog}.rs`；测试 `pkg/server/pg_transaction_test.rs`。


## 上下文


TIDB_TRX 是按 Domain 过滤的进程内表。复用 TiDB Go 的 SQL 节点汇总思路和现有节点注册，不复用按用户过滤的 MySQL 诊断视图。

按无人值守方式执行：常规、可逆、低风险事项自行选择符合仓库约定的最佳可行方案，遇到问题先调查修复并继续；仅在关键歧义无法消除或确需新增授权时集中询问，记录决策和阻塞证据，不重复请求已有授权。

从仓库根读取 `AGENTS.md`、目标子目录 `AGENTS.md`、`PLANS.md`，有 `doc.go` 时先读。先用 `skills/rustcodegraph/SKILL.md` 核对索引及现行符号。涉及 DDL 先读 `docs/agents/ddl/README.md`。测试与 Rust 源分文件，保留既有版权头，完成修复的 Rust 文件顶部补齐 `// Copyright 2026 AsterSQL.`。外部依赖沿现有已发布 tag。

对行为变更先 `cargo fmt --all`，再运行明确的失败验证，实施后同一过滤命令必须命中并通过至少一项。测试前按 `docs/agents/testing-flow.md` 决定 failpoint 与 Bazel 准备。仅 Rust 局部变更且未满足仓库 Bazel 触发项时无需准备；禁用默认 `make bazel_lint_changed`。Ready 运行 `cargo fmt --all -- --check`、`make lint`、`git diff --check`、`git diff --cached --check`，验证技能若缺失按仓库矩阵选检查并记录。真实服务使用任务独占临时资源，关闭连接、事务和子进程后再释放 Cargo 槽位。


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
10. 最终验证记录包含实际槽位、绝对路径 `CARGO_TARGET_DIR`、确切命令、退出码和有效测试数量；Rust 代码修改后先运行 `cargo fmt --all`，再运行相应验证。编译成功或零测试不能替代行为验收证据。


## 测试计划


crate 为 `astersql-server`，workspace lib 入口 `pkg/server/lib.rs`，默认 features。

- 失败验证命令为 `cargo test -p astersql-server --lib pg_transaction_test::cat14_59_active_xid -- --exact --nocapture --test-threads=1`。
- 预期失败为 冻结 pg_locks 请求返回完整原生 TSO 或漏掉尚未写入的已分配事务，age 以负 TSO 排序。
- 通过验证的精确 Cargo 命令为 `cargo test -p astersql-server --lib pg_transaction_test::cat14_59_active_xid -- --exact --nocapture --test-threads=1`。
- 使用真实 Domain、ConcreteSessionDriver、PG 监听器或真实 TiKV。同步屏障及现有故障注入只用于控制确定性，权限和事务结果来自真实 SQL。


## 步骤


1. 先让严格探针验证仅调用 txid_current 的事务即可从第二连接看到。按两套参考端测错误进入 E 时的锁释放时点。增加提交、回滚、连接中止、同一节点多会话以及远端读取失败用例。
2. 复用现有 PG 会话生命周期登记和注销活跃 XID。选择现有 SQL 节点发现与内部跨节点读取通道，发布最小字段。若 Rust 现有通道缺必需能力，只加 PG 所需局部接线或采用复用现有租约的 PG 专用共享登记，记录两者在失联、进程异常、流量与清理方面的取舍。跨节点证据必须证明身份域一致及失败时不会静默漏报。
3. 用真实活跃状态供应本任务需要的 pg_locks.transactionid，保留权限及其他锁字段现有门禁。实现本任务所需 age(xid) 的签名、类型、NULL 和参考计数语义，核对保留值与可分配边界。禁用 ScanLock 全库扫描、CheckTxnStatus 等会改变底层事务状态的路径。
4. 原始锁模板按参考语义挑选最旧活跃 XID，即使较新事务先提交也不误删旧事务。交接跨节点入口和失败行为供真实 TiKV 验收。


## 验证


同进程聚焦测试不能代替批次 7 的两个独立 SQL 进程。 Ready 及适用前置检查见上下文。报告前后退出码、有效测试数、实际值和 SQLSTATE、完整基线 SHA、槽位与绝对 target 路径、差异自审、正确性/兼容性/性能风险和未验证范围。


## 完成


所有适用验证通过后置 `已完成`，有实际变更时使用 `$git-commit`，仅状态或删除无需提交。将完整实现 SHA、可复跑命令和接口记录在后续交接证据中，再删除本编号文件。上游批次的证据追加到本计划目录的 `证据.md`，可由独立文档提交留存；最终批次按原任务的证据契约交接。验证因无关环境不可运行时可置 `已完成，待回归`，保留任务文件。能力缺口导致失败时用 `已阻塞` 并只在本文件记录条件、命令和已证范围。


## 进度


- [ ] 核验前置接口与基线。
- [ ] 取得计划要求的行为证据。
- [ ] 完成 Ready、差异自审及交接。


## 发现


本轮仅规划，尚无本批执行结果。


## 决策


依照总计划复用现有 KV 提交和回滚机制。对新增接口、重试语义或验证路线的调整，在执行时记入本节。


## 结果


本批尚未实施。完成证据以执行时的新结果为准。
