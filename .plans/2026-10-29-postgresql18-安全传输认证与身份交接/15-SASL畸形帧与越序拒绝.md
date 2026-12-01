# 任务 15: SASL畸形帧与越序拒绝

批次：【批次 15】；依赖批次：12。

状态：已阻塞

目的：长度截断/超限、重复属性、非法base64、必需扩展、缺first、重复final、错proof长度、错c=均有界拒绝且无执行。

来源任务：`.plans/2026-10-24-postgresql18-后续整体实施/15-安全传输认证与身份交接.md`，后续整体实施大计划15；路线图第7章TLS/SCRAM。

预计会话范围：只处理“SASL畸形帧与越序拒绝”这一验收目标及必要局部接线、相邻测试，可在一个聚焦会话内理解和交接。来源依赖缺失不在本任务补建。线性推荐顺序为1—22；每批仅一个任务，不与其他编号任务并行；外部计划同文件或共享验证资源占用时也须串行。

## 文件

- 候选生产修改：`pkg/server/pg_conn.rs` `pkg/server/pg_scram.rs` 。仅在断言证明需要时修改。
- 独立测试：`pkg/server/pg_conn_test.rs`；待新增测试函数或同前缀测试组 `pg15_scram_frames`，当前不存在，不宣称已运行。

## 上下文

crate为 `astersql-server`，manifest在 `pkg/server/Cargo.toml`，workspace在根Cargo.toml；默认features，autotests=false，测试由lib.rs显式挂载。现有rustls 0.23和base64可复用，生产入口为Server→PgService及ConcreteSessionDriver。

依赖门槛：依赖任务12；任务14若因外部权限阻塞，此任务仅依赖已完成认证接口，允许按显式依赖继续。

编号批次表示避免写入冲突的推荐顺序，不把无业务依赖的前序任务人为升级为前提；如无关前序阻塞，可在它停止写入后按本文件依赖列继续。生产凭证和授权硬门槛不得绕过。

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

- 行为：长度截断/超限、重复属性、非法base64、必需扩展、缺first、重复final、错proof长度、错c=均有界拒绝且无执行。
- 失败验证测试：在 `pkg/server/pg_conn_test.rs` 新增 `pg15_scram_frames` 前缀测试；复用现有真实listener和共享内核夹具，不放在生产源文件内。
- 失败验证命令：`cargo test -p astersql-server --lib pg15_scram_frames -- --test-threads=1`。
- 预期失败原因：新状态机的正常交换不能证明非法消息或缓冲SQL不会穿过门禁。 若依赖完成后已满足此行为，保留当前通过证据，只补覆盖，不故意破坏生产代码制造红灯。
- 通过验证命令：`cargo test -p astersql-server --lib pg15_scram_frames -- --test-threads=1`，同输入同断言；至少1个有效测试且目标子场景全部执行，不接受ignored/过滤为0。
- 模拟策略：TLS/协议用真实临时TCP和真实TLS库；认证接线用真实共享凭证/会话；算法用独立固定向量。仅故障签名、时钟期限或底层IO异常允许在清晰边界注入，不能mock认证成功或SQL结果。

## 步骤

1. 阅读依赖证据与本任务相关源码及相邻测试，确认基线实际行为；先写独立失败测试并运行上述命令，记录运行期断言失败。
2. 逐类构造真实TCP帧，完整可写PG状态返回脱敏ErrorResponse后关闭；损坏传输允许EOF，不伪造SQLSTATE。每例复核无Ok/K/Z、无use_db和SQL副作用，后续健康连接成功。仅扩展状态检查，不增加未开放机制。
3. `cargo fmt --all` 后运行同命令验证通过；再运行相邻开发认证隔离回归 `cargo test -p astersql-server --lib startup_auth_roundtrip -- --test-threads=1`，确保测试确实执行。
4. 完成Ready适用检查和差异自审；只在断言持续通过时做本任务内重构。测试的临时证书、库/角色、socket、子进程及线程在成功、失败、中断时都清理；不得提前释放槽位。

## 验证

执行 `cargo test -p astersql-server --lib pg15_scram_frames -- --test-threads=1`、`cargo test -p astersql-server --lib startup_auth_roundtrip -- --test-threads=1`、`make lint`、`git diff --check`。Rust代码修改后先 `cargo fmt --all`；这些命令从仓库根运行并继承领取槽位的绝对CARGO_TARGET_DIR。

预期为全部目标断言通过、失败数0、有效测试数大于0，且明确记录 `pg15_scram_frames` 的每个子场景。输出敏感错误前先脱敏。所需证据包括首次行为失败、最终通过、退出码、实际测试数、TLS/认证阶段及消息顺序、适用SQLSTATE、无执行副作用、资源前后值和健康连接恢复。不适用SQL结果的传输/算法测试明确记值/NULL/OID不适用，不虚构证据。

## 实施约束与交付检查

从仓库根目录执行。先读根 AGENTS.md、pkg/server/AGENTS.md、PLANS.md、docs/agents/testing-flow.md 和本任务引用的路线图契约。当前目标server/privilege包没有doc.go；执行时如新增则先读。代码导航先用skills/rustcodegraph/SKILL.md检查索引，图未覆盖再用rg。只修改列明目标及不可缺少的局部消费者，新增落点须先在本任务记录依据。不得因依赖缺失扩建子系统。

实施用WIP聚焦测试，交付用Ready适用检查；验证技能当前缺失，按根规则手工执行并报告。Rust修改后先运行 `cargo fmt --all`，检查并排除无关格式化差异，然后运行本任务命令及 `make lint`、`git diff --check`。测试命令使用默认features，不加自创feature或绕开workspace；先用相同过滤器的 `-- --list` 核实注册，但列举成功不算行为证据。代码修复保留PingCAP版权，并在真正可用后增加/保留顶部 `// Copyright 2026 AsterSQL.`；全新原创文件不伪造PingCAP版权。

新Rust文件在lib.rs注册，同目录独立 *_test.rs 放测试，不把测试函数写入生产源文件。如新增/删除Go源、改变Go导入/顶层Test、Go依赖或Bazel元数据等命中根完整触发清单，先 `make bazel_prepare` 再验证并纳入元数据；Go failpoint测试必须按testing-flow启用且最终禁用。禁止默认 `make bazel_lint_changed` 或昂贵广扫。既有Go回归失败可按根规则记录，不阻塞已经充分验证的Rust行为。

外部Rust依赖如需移植，必须独立上游提交并打tag、统一Git tag引用，禁止vendor/third_party/本地patch；清理临时副本。无法在本任务窄范围完成则登记依赖，不扩写。测试优先真实本地TCP和共享内核，不能用mock查询结果验收身份授权。需要实存储时先按 docs/rust/rust-postgresql-tikv-runbook.md 和testing-flow启动隔离后台Playground，验证后关闭自己的进程/数据；不删除用户服务。DDL行为变更不在范围，若确需变更则先登记依赖并阅读DDL说明，不自行扩建。

## 完成

同一输入取得运行期失败与通过证据；已有正确行为允许只增加覆盖并记录基线通过。编译失败、零测试、跳过或缺夹具成功返回均不算完成。保存脱敏命令、退出码、有效测试数、资源回收观察和完整提交SHA；不得保存口令/verifier/proof/signature/私钥/取消secret/含密DSN。18.4和18.6分别记录，未知字段不默认相等。

状态只用未开始、已完成、已阻塞、待回归。实际依赖缺失记已阻塞；只有无关环境原因妨碍剩余验证且实现证据充分时可记待回归并保留文件，不能用此状态绕过真实凭证或授权门槛。最终按Agent Output Contract报告文件、WIP/Ready及理由、正确性/兼容性/性能风险、确切命令和未验证范围。有实际代码/测试/配置/文档变更时使用 $git-commit 仅提交本任务；只有编号文件状态或删除则不单独提交。完成证据先进入最终回复，再删除已完成编号文件；阻塞和待回归文件保留。plan.md始终只读。

## Progress

- [x] 核对批次 12、共享凭证入口及认证门禁。
- [x] 记录修复前运行期失败及修复后进程内回归证据。
- [x] 完成输入校验与阶段判断修复、自审和限于本次交付的 Ready 检查，已提交代码和测试。
- [ ] 取得原计划要求的真实 TLS/TCP、共享会话及资源回收证据。按本次收窄后的执行范围保留此任务文件。
- [ ] 2026-12-01 按恢复指令取得替代验收证据。进程内覆盖实际消息读取、认证阶段与致命错误编码，正常 TLS 回归覆盖真实身份、查询和资源清理。

## Surprises & Discoveries

批次 12 的交付提交为 `4043d0d46ef18307411042971178981d05c8b26a`。源码已接入共享凭证查询、proof 验证和成功后的身份交接。静态审阅确认身份绑定先于选库和 SQL，连接层读取通用消息时在分配前检查长度。进程内长度用例仅覆盖 SASL 声明长度解析。

基线 2 个测试实际执行，空扩展值被接受的断言失败，无效 final 不交付身份的用例通过。修复后 initial 用例覆盖长度字段截断、内容截断、声明长度超出输入、缺 first、final 越序、重复属性、必需扩展、空扩展，并保留空用户名及有效可选扩展。final 用例覆盖重复属性、必需扩展、空扩展、错误通道绑定、错误 proof 字节长度、非法 base64 和缺 proof，各例均返回格式错误且无已验证身份。合法合成 proof 释放预期的匹配身份。

## Decision Log

2026-10-29：沿来源大计划15限定的单一行为拆分；复用共享内核，缺生产依赖则阻塞；不把开发认证升级为生产证据。实现选择和有依据的预算数值在此续记。

2026-11-28 依照本次追加指令，验证限于直接调用进程内解析和状态 API。按 RFC 5802 第 7 节拒绝空扩展值，同时保留 PostgreSQL 的空用户名兼容。生产变更仅涉及 `pg_scram.rs` 的属性校验和一次性待验证状态，以及 `pg_conn.rs` 的必要调用接线与启动后认证响应阶段检查。后者沿既有 `08P01` 致命错误出口处理。测试落在已有独立文件 `pg_scram_test.rs`，因此无需启动监听器或数据库。

## Outcomes & Retrospective

代码及独立测试提交为 `255917582f76766f0dd64924dd3430cb3b560ef3`。WIP 用于取得定向失败证据，Ready 检查覆盖本次可交付的 Rust 改动。两阶段动态领取槽位 1，`CARGO_TARGET_DIR` 和 `CARGO_BUILD_BUILD_DIR` 均为 `/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`。进程组已退出，自有锁已释放，缓存已保留。

| 确切命令 | 退出码与实际结果 |
| --- | --- |
| `cargo fmt --all` | 修复前后均为 0 |
| `cargo test -p astersql-server --lib pg15_scram_frames -- --list` | 修复前后均为 0，分别注册 2 和 3 个测试 |
| `cargo test -p astersql-server --lib pg15_scram_frames -- --test-threads=1` | 修复前 101，1 通过、1 失败；修复后 0，3 通过 |
| `cargo test -p astersql-server --lib pg15_scram_proof -- --test-threads=1` | 0，3 通过 |
| `cargo test -p astersql-server --lib pg15_scram_verifier -- --test-threads=1` | 0，7 通过 |
| `make lint` | 0 |
| `git diff --check`、`git diff --cached --check` | 均为 0 |

完整验收仍缺真实 TLS/TCP 观测，包括传输层超限、重复 final 的连接行为、脱敏错误及消息顺序、选库和 SQL 副作用、资源计数与健康连接恢复。`startup_auth_roundtrip` 涉及真实连接，本次未运行。进程内测试没有创建证书、套接字或会话，SQL 值、NULL、OID 与连接资源快照均不适用。PostgreSQL 18.4、18.6 客户端兼容性和性能未实测。整体 `plan.md` 保持原样。

2026-11-28 在共享工作区复核，三个 Rust 文件与交付提交一致。重试 `cargo test -p astersql-server --lib pg_scram_test:: -- --list`，退出码 0，注册 13 个进程内用例。随后运行 `cargo test -p astersql-server --lib pg_scram_test:: -- --test-threads=1`，退出码 0，13 通过、0 失败、0 忽略。动态领取槽位 1，两个 Cargo 目录沿用上表路径，进程组退出后释放锁并保留缓存。

替代方案复核确认，一次性状态只覆盖验证对象自身的生命周期。连接层先写启动成功消息，再进入识别后续认证响应的循环。因此源码只能证明晚到的认证响应会进入关闭路径，无法支持重复 final 场景无启动成功消息的验收声明。连接层读取和清理使用实际 TCP/TLS 与共享会话，现有无网络路径无法观测该行为。受本次仅限进程内验证的范围约束，缺口属于任务本身，状态维持已阻塞。

2026-12-01 恢复后以两层回归替代专项网络负例。`pg_conn.rs` 的最小接线让生产消息读取器显式接收 SASL 或已就绪阶段，并复用现有致命错误写入边界。断言放在 `pg_conn_test.rs`，调用实际读取器和 SCRAM 交换，使用有界内存输入。真实连接只运行已有的正常 TLS 登录、查询与清理用例 `pg15_scram_identity`。认证前的拒绝必须没有成功消息。认证成功后收到的重复响应必须进入独立的终止路径，先前已经发出的启动成功消息保留在该连接历史中。
