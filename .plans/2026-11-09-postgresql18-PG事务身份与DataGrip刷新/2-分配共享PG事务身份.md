# 任务 2：分配共享PG事务身份


批次：【批次 2】依赖批次 1。本计划按 1 → 2 → 3 → 4 → 5 → 6 → 7 → 8 串行，无并行批次。

状态：未开始

目的：让 PG 会话对同一个逻辑事务取得同一个集群 XID，先接通 txid_current()。

来源任务：[目录权限任务 59](../2026-10-29-postgresql18-目录权限可见性与内省链/59-DataGrip数据库模式刷新.md)；[目录上游任务 2](../2026-11-09-postgresql18-目录上游事实/2-目录行事务身份.md)的共享身份接口只实现一次。

预计会话范围：只完成本文件的行为、必要局部接线和聚焦验证。共享协议或故障语义仍无法满足时，在本任务记录阻塞。


## 文件


候选 `pkg/session/runtime/transaction.rs`、`pkg/session/runtime/control.rs`、`pkg/meta/meta.rs`、`pkg/server/{conn,runtime,pg_catalog}.rs`；测试 `pkg/server/pg_transaction_test.rs`。


## 上下文


原生 KV 使用 StartTS/CommitTS；现有 meta 分配器提供事务写入模式。先查上游任务 2 是否已有接口，复用唯一分配器。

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

- 失败验证命令为 `cargo test -p astersql-server --lib pg_transaction_test::cat14_59_xid_lifecycle -- --exact --nocapture --test-threads=1`。
- 预期失败为 隐式请求返回 0 或显式请求暴露 TSO；同一逻辑身份无法独立于 TSO 验证。
- 通过验证的精确 Cargo 命令为 `cargo test -p astersql-server --lib pg_transaction_test::cat14_59_xid_lifecycle -- --exact --nocapture --test-threads=1`。
- 使用真实 Domain、ConcreteSessionDriver、PG 监听器或真实 TiKV。同步屏障及现有故障注入只用于控制确定性，权限和事务结果来自真实 SQL。


## 步骤


1. 先测显式事务重复读取、独立隐式事务、失败状态、回滚、重连与重启后的唯一性。用两个独立会话验证分配顺序，不把提交顺序当分配顺序。针对重试注入只允许现有事务失败同步设施，记录一项可重复失败。
2. 用现有 KV 事务 API 在独立 PG 元数据键中预留单调的事务序号。分配结果一旦对外可见，用户事务回滚也不能回收该值。首期逐号分配；禁止从各节点预留不相邻区间后按发放时间混用。未建立回绕和旧目录版本管理前，到边界明确失败并验证无目录副作用。
3. 在 PG 事务上下文按需分配，只有 PG 事务要求身份时走分配；读过事务号后，写目录仍复用该号。连接关闭、错误、成功和失败提交都走已有事务生命周期。用持久键的原子更新处理并发分配，处理可重试失败并报告新增 KV 请求。
4. 让原始 txid_current 模板读取该身份。约定并交接分配、当前计数、读取当前事务身份三个行为接口，供后续批次复用。保持 MySQL 事务路径及现有 KV 协议。


## 验证


邻近验证使用 `cargo test -p astersql-server --lib pg_transaction_test::pg12_mysql_dml_coexist -- --exact --nocapture --test-threads=1`。 Ready 及适用前置检查见上下文。报告前后退出码、有效测试数、实际值和 SQLSTATE、完整基线 SHA、槽位与绝对 target 路径、差异自审、正确性/兼容性/性能风险和未验证范围。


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
