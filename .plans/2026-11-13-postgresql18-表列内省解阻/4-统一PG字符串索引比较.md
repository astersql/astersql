# 任务 4：统一PG字符串索引比较

批次：【批次 4】。依赖批次：无（顺序在批次3之后）。线性执行1→2→3→4→5→6→7→8，无并行批次。

状态：未开始

目的：证明并接通冻结 varchar 键在写入、回填、范围读取和唯一检查中的一致比较规则。

来源任务：目录上游事实任务 3 的比较语义前提。

预计会话范围：仅实现下面一个行为故事及其必要局部接线。候选修改不等于全部必改；若出现独立子系统缺口，先完成可分离的范围内工作并记录阻塞。

## 文件

- 候选修改：`pkg/session/runtime/row_codec.rs`。
- 候选修改：`pkg/session/runtime/ddl.rs`。
- 候选修改：`pkg/session/runtime/relational_scan.rs`。
- 候选修改：`pkg/session/runtime/dml.rs`（现有 backfill_relational_index）。
- 候选修改：`pkg/tablecodec/tablecodec.rs`。
- 候选修改：`pkg/util/codec/codec.rs`。
- 候选修改：`pkg/util/collate/collate.rs`。
- 测试：`pkg/server/pg_catalog_test.rs`，新增 `cat60_varchar_index_order`（规划名称，当前待新增）。
- 必要的可复现脚本：`pkg/server/testdata/cat14_60/`，沿现有 libpq/参考集群工厂，不新建测试框架。

## 上下文

encodeString 在启用 new collation 时使用 Datum.Collation 的 ImmutableKey；旧探针发现 NewStringDatum 使用 MySQL 默认规则。不能从 pg_collation 的100/default注册行推导执行语义。上述路径仅为候选，先导航验证实际调用链，最小修改真实拥有者。

按无人值守方式执行：常规、可逆、低风险事项自行选择符合仓库约定的最佳可行方案，遇到问题先调查修复并继续；仅在关键歧义无法消除或确需新增授权时集中询问，记录决策和阻塞证据，不重复请求已有授权。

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

crate：astersql-server，workspace已包含，pkg/server/Cargo.toml 的lib入口lib.rs、autotests=false；使用默认features，不新增feature，pg_catalog_test和pg_datagrip_test已注册。测试必须经真实Domain/ConcreteSessionDriver/PgService或真实元数据发布入口，不能仅断言mock输出。

行为：两版 PG 参考使用原冻结夹具和原数据库 locale，记录 pg_config、collation 声明与实际比较。以 A/a/a空格/é/组合Unicode/空串/NULL 验证排序、相等、唯一冲突与范围边界；分别在建索引前后插入、已有数据回填、更新索引键后读取及 Domain 重载。要证明走真实索引，记录可用执行计划或已有索引读取入口，并与全表读取结果交叉核对。相同 int4/varchar 复合键保持顺序。不通过全局修改 MySQL 默认 collation 实现 PG 行为。

失败验证测试：上述独立测试文件中的 `cat60_varchar_index_order`。

失败验证命令（先新增测试，再生产修改）：`cargo test -p astersql-server --lib pg_catalog_test::cat60_varchar_index_order -- --exact --nocapture --test-threads=1`。

预期失败原因：当前 PG varchar 比较声明不能证明和冻结参考一致，可能发生尾空格、大小写或范围读取差异；已有正确分支记录新增覆盖通过，不故意造错。 编译失败不属于有效红灯。

通过验证命令（同输入/断言）：`cargo test -p astersql-server --lib pg_catalog_test::cat60_varchar_index_order -- --exact --nocapture --test-threads=1`。

模拟策略：不mock授权、对象事实、比较器输出或元数据发布；仅允许无外部副作用的同步屏障，边界状态可用现有测试夹具。参考端和真实非owner行为不可静默跳过。

## 比较语义边界

先检查原冻结夹具能否通过现有合法数据库/列声明持久表达参考的C/UTF8规则。优先选择已有二进制且保留尾空格的规则，必须以行为测试证明；另一方案为引入PG专用比较编码，只有既有规则确实不满足且改动仍局部时采用。不得静默改变原夹具locale、把数据库default映射到未经证明的MySQL规则、或新增产品选择以通过。如果原声明不能表达目标，记录确切缺口并阻塞任务5/8；不把未经确认的locale等价写成事实。

## 步骤

1. 核对依赖完整SHA和保留证据、现有实现与最近测试；确定必要修改路径。
2. 新增上面的测试和必要参考探针；领取槽位后先运行 `cargo fmt --all`，再运行失败验证，保存运行期失败与退出码。
3. 仅为本行为修复真实生产来源与局部接线，保留范围外门禁；Rust修改后先运行 `cargo fmt --all`。
4. 执行同一通过命令；至少1项有效测试通过，必要重构后重跑受影响测试，完成Ready和差异自审。
5. 按完成契约提交和交接，保存来源任务可复用的独立证据。

## 验证

从仓库根目录，在已领取槽位的环境执行：

    cargo fmt --all
    cargo test -p astersql-server --lib pg_catalog_test::cat60_varchar_index_order -- --exact --nocapture --test-threads=1
    cargo fmt --all -- --check
    make lint
    git diff --check

预期：精确测试退出0且1 passed、0 failed、0 ignored；格式与差异检查退出0；make lint按实际输出记录，不隐藏失败。每次新增行为测试先保存有效红灯，已有正确分支可记录新增覆盖直接通过。

## 执行与交付约束

从仓库根目录执行。先读根 AGENTS.md、pkg/server/AGENTS.md、PLANS.md、目标目录就近 AGENTS.md 和 doc.go（存在时），涉及 DDL 读 docs/agents/ddl/README.md；导航优先 skills/rustcodegraph/SKILL.md，检查索引新鲜度，图未覆盖或过期时用 rg 核实。保留 PingCAP 版权，可用 Rust 文件顶部增加 // Copyright 2026 AsterSQL.；单元测试与生产源文件分离，不改变 Go 既有行为。候选路径不表示授权重建子系统；新增持久字段不要求旧数据迁移，未知事实继续拒绝。若修改导致 DDL README 或就近 .rs.md 行为说明漂移，同步修正对应说明；变更 docs/agents 时执行 agents-review-guide。

所有任务串行，共享 pg_catalog、元数据、cargo fmt、make lint 和服务验证不能重叠。旧目录上游事实任务2/3不得与本计划同时实施；先检查已有提交，复用已交付行为，仅实现差额。外部 Rust 依赖只能在独立上游移植提交打tag并统一引用，禁止本地patch/vendor；本计划不预期依赖变更。

WIP 运行本任务精确过滤测试。Ready 复用仍覆盖交付差异的通过证据，再运行 cargo fmt --all -- --check、make lint、git diff --check，必要时重跑直接受影响的前序测试。当前 .agents/skills/tidb-verify-profile/SKILL.md 未找到，执行时重查，不声称调用缺失技能。纯 Rust 不自动触发 bazel_prepare；如出现根 AGENTS.md 完整触发清单中的任一项，构建测试前运行 make bazel_prepare 并保留生成变更。不得默认运行 make bazel_lint_changed。若运行 Go 包测试，按 testing-flow 检查 failpoint 并确保最终禁用；无关既有 Go 失败单列。

参考 PostgreSQL 18.4/18.6 各保存 pg_config、server_version_num、二进制散列、locale、完整SQL/参数/描述/值及退出码。现有安装候选为 /opt/homebrew/opt/postgresql@18/bin 和 /Users/Shared/work/dir/data/software/postgresql-18.6-reference/install/bin，须核实实际版本，不能把目录名当版本。参考工厂复用 pkg/server/testdata/cat14_59/xid_contract.py 的 reference_cluster 和 cat14_50/libpq.py；新增脚本放 cat14_60，不改冻结输入，脚本须有可复现命令，不依赖历史/tmp文件。

每轮仅创建自己的临时库/角色、私有socket与监听器；finally/Drop覆盖失败和中断，关闭portal/statement、回滚、删除自建对象/角色、关闭服务和Domain并确认不可连接，最后释放槽位。需真实TiKV时按 docs/rust/rust-postgresql-tikv-runbook.md 与 testing-flow 启动后台自有实例并清理，不重启用户服务。不要输出秘密/DSN。未跑GUI和性能须明确说明；冻结回放不等于UI最终通过。

## 完成

必须记录精确文件/符号、行为断言、实现前运行期失败及实现后通过、命令、退出码、有效测试数、完整HEAD、参考构建、实际槽位、绝对CARGO_TARGET_DIR、正确性/兼容性/性能风险及未验证项。每项生产变更解释为何是本任务必需的局部接线。新增测试均应命中1项，不允许skip、忽略、桩或零测试替代；已有正确实现允许新增覆盖直接通过并注明。

在本目录证据.md中保存可追溯行为、完整提交SHA及独立复现命令（首个完成任务新建，后续串行追加），再向来源任务交接。任务1–3对应旧目录上游事实任务2，任务4–5对应旧任务3；只有其完整验收均有证据时才能更新来源完成状态。原任务60在所有必要接口齐全前维持阻塞。不得修改任何已存在或本计划的只读plan.md。

有实际代码、测试、配置或文档变更时使用 $git-commit，仅提交本任务内容并排除无关变更；只有编号文件状态或删除不单独提交。通过后记录证据并在最终回复报告，删除本编号文件；阻塞则先查证与合理排障，仅在本编号文件记录具体原因、已尝试方案、缺失接口和责任范围，保留文件；实现完成但因无关环境缺验证可标待回归，不能宣称通过。

## 进度

- [ ] 聚焦运行期失败或既有正确行为新增覆盖。
- [ ] 最小实现和同输入通过。
- [ ] Ready、自审、提交和证据交接。

## 发现

规划基线为953c2adf2747c088b8ecd224f7dd8587eaf8ac07；执行时记录新增事实，不以历史证据代替当前验收。

## 决策

复用现有共享事实、工厂及编码；只修本任务断言要求的路径。需要扩大独立子系统时记录范围与阻塞，不吞并其他任务。

## 结果

当前仅规划，尚无本任务新增验证证据。
