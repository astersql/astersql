# 任务 22: SCRAM口令字节兼容边界

批次：【批次 22】；依赖批次：1、9、10、11、20。

状态：已阻塞

目的：普通和非ASCII口令、SASLprep禁止序列及非法UTF8原字节回退遵循参考行为，客户端与共享凭证来源不静默改密码。

来源任务：`.plans/2026-10-24-postgresql18-后续整体实施/15-安全传输认证与身份交接.md`，后续整体实施大计划15；路线图第7章TLS/SCRAM。

预计会话范围：只处理“SCRAM口令字节兼容边界”这一验收目标及必要局部接线、相邻测试，可在一个聚焦会话内理解和交接。来源依赖缺失不在本任务补建。线性推荐顺序为1—22；每批仅一个任务，不与其他编号任务并行；外部计划同文件或共享验证资源占用时也须串行。

## 文件

- 候选测试修改：`pkg/server/pg_client_integration_test.rs` `pkg/server/testdata/pg_security_libpq.py` 。仅在断言证明需要时修改。
- 独立测试：`pkg/server/pg_client_integration_test.rs` 的 `pg15_scram_password_bytes`；执行结果按客户端版本记录在下方。

## 上下文

crate为 `astersql-server`，manifest在 `pkg/server/Cargo.toml`，workspace在根Cargo.toml；默认features，autotests=false，测试由lib.rs显式挂载。现有rustls 0.23和base64可复用，生产入口为Server→PgService及ConcreteSessionDriver。

依赖门槛：任务20真实凭证与安全连接证据已完成；任务21的签名故障仅允许测试注入；任务22还依赖真实凭证来源的字节策略。缺依赖则已阻塞。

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

此任务以新增真实客户端回归为主：若现有客户端行为正确，直接记录当前通过；仅当发现本范围行为缺陷时使用失败—修复—通过闭环，不故意损坏实现制造红灯。

- 行为：普通和非ASCII口令、SASLprep禁止序列及非法UTF8原字节回退遵循参考行为，客户端与共享凭证来源不静默改密码。
- 失败验证测试：在 `pkg/server/pg_client_integration_test.rs` 新增 `pg15_scram_password_bytes` 前缀测试；复用现有真实listener和共享内核夹具，不放在生产源文件内。
- 失败验证命令：`cargo test -p astersql-server --lib pg15_scram_password_bytes -- --test-threads=1`。
- 预期失败原因：正确ASCII凭证不能证明非ASCII及原字节回退的派生边界。 若现行为已正确，只补覆盖并取得当前通过证据。
- 通过验证命令：`cargo test -p astersql-server --lib pg15_scram_password_bytes -- --test-threads=1`，同输入同断言；至少1个有效测试且目标子场景全部执行，不接受ignored/过滤为0。
- 模拟策略：TLS/协议用真实临时TCP和真实TLS库；认证接线用真实共享凭证/会话；算法用独立固定向量。仅故障签名、时钟期限或底层IO异常允许在清晰边界注入，不能mock认证成功或SQL结果。

## 步骤

1. 阅读依赖证据与本任务相关源码及相邻测试，确认基线实际行为；先写独立失败测试并运行上述命令，记录运行期断言失败。
2. 复用任务1确认的真实共享凭证来源和任务20的独立libpq夹具，在pg_security_libpq.py新增password-bytes模式；角色和密码只在隔离临时fixture中创建并清理。固定普通UTF8、需SASLprep处理、禁止序列和非法UTF8四类输入，以独立参考端生成的verifier/证明向量交叉验证；libpq接口无法表达的原字节场景用独立密码学向量明确标注覆盖范围，不声称libpq实测。server仅校验verifier/proof，不增加存储或密码迁移；若生产凭证来源预处理能力缺失，记录依赖阻塞，不在PG层另造密码库。
3. `cargo fmt --all` 后运行同命令验证通过；再运行相邻开发认证隔离回归 `cargo test -p astersql-server --lib startup_auth_roundtrip -- --test-threads=1`，确保测试确实执行。
4. 完成Ready适用检查和差异自审；只在断言持续通过时做本任务内重构。测试的临时证书、库/角色、socket、子进程及线程在成功、失败、中断时都清理；不得提前释放槽位。

## 验证

执行 `cargo test -p astersql-server --lib pg15_scram_password_bytes -- --test-threads=1`、`cargo test -p astersql-server --lib startup_auth_roundtrip -- --test-threads=1`、`make lint`、`git diff --check`。Rust代码修改后先 `cargo fmt --all`；这些命令从仓库根运行并继承领取槽位的绝对CARGO_TARGET_DIR。

预期为全部目标断言通过、失败数0、有效测试数大于0，且明确记录 `pg15_scram_password_bytes` 的每个子场景。输出敏感错误前先脱敏。所需证据包括首次行为失败、最终通过、退出码、实际测试数、TLS/认证阶段及消息顺序、适用SQLSTATE、无执行副作用、资源前后值和健康连接恢复。不适用SQL结果的传输/算法测试明确记值/NULL/OID不适用，不虚构证据。

## 实施约束与交付检查

从仓库根目录执行。先读根 AGENTS.md、pkg/server/AGENTS.md、PLANS.md、docs/agents/testing-flow.md 和本任务引用的路线图契约。当前目标server/privilege包没有doc.go；执行时如新增则先读。代码导航先用skills/rustcodegraph/SKILL.md检查索引，图未覆盖再用rg。只修改列明目标及不可缺少的局部消费者，新增落点须先在本任务记录依据。不得因依赖缺失扩建子系统。

实施用WIP聚焦测试，交付用Ready适用检查；验证技能当前缺失，按根规则手工执行并报告。Rust修改后先运行 `cargo fmt --all`，检查并排除无关格式化差异，然后运行本任务命令及 `make lint`、`git diff --check`。测试命令使用默认features，不加自创feature或绕开workspace；先用相同过滤器的 `-- --list` 核实注册，但列举成功不算行为证据。代码修复保留PingCAP版权，并在真正可用后增加/保留顶部 `// Copyright 2026 AsterSQL.`；全新原创文件不伪造PingCAP版权。

新Rust文件在lib.rs注册，同目录独立 *_test.rs 放测试，不把测试函数写入生产源文件。如新增/删除Go源、改变Go导入/顶层Test、Go依赖或Bazel元数据等命中根完整触发清单，先 `make bazel_prepare` 再验证并纳入元数据；Go failpoint测试必须按testing-flow启用且最终禁用。禁止默认 `make bazel_lint_changed` 或昂贵广扫。既有Go回归失败可按根规则记录，不阻塞已经充分验证的Rust行为。

外部Rust依赖如需移植，必须独立上游提交并打tag、统一Git tag引用，禁止vendor/third_party/本地patch；清理临时副本。无法在本任务窄范围完成则登记依赖，不扩写。测试优先真实本地TCP和共享内核，不能用mock查询结果验收身份授权。需要实存储时先按 docs/rust/rust-postgresql-tikv-runbook.md 和testing-flow启动隔离后台Playground，验证后关闭自己的进程/数据；不删除用户服务。DDL行为变更不在范围，若确需变更则先登记依赖并阅读DDL说明，不自行扩建。

## 完成

同一输入取得运行期失败与通过证据；已有正确行为允许只增加覆盖并记录基线通过。编译失败、零测试、跳过或缺夹具成功返回均不算完成。保存脱敏命令、退出码、有效测试数、资源回收观察和完整提交SHA；不得保存口令/verifier/proof/signature/私钥/取消secret/含密DSN。18.4和18.6分别记录，未知字段不默认相等。

状态只用未开始、已完成、已阻塞、待回归。实际依赖缺失记已阻塞；只有无关环境原因妨碍剩余验证且实现证据充分时可记待回归并保留文件，不能用此状态绕过真实凭证或授权门槛。最终按Agent Output Contract报告文件、WIP/Ready及理由、正确性/兼容性/性能风险、确切命令和未验证范围。有实际代码/测试/配置/文档变更时使用 $git-commit 仅提交本任务；只有编号文件状态或删除则不单独提交。完成证据先进入最终回复，再删除已完成编号文件；阻塞和待回归文件保留。plan.md始终只读。

## Progress

- [x] 核对依赖、生产入口与本任务范围，确认生产 verifier 生成方的口令字节策略缺失。
- [x] 新增 libpq 派生和共享账户端到端回归，独立派生检查已覆盖四类输入。
- [x] 记录 libpq 18.4 和 18.6 下已有正确行为的端到端证据。
- [x] 完成限定范围内的测试实现及聚焦通过验证。
- [ ] 完成Ready适用检查、自审、提交和交接。

## Surprises & Discoveries

2026-12-02：`PQencryptPasswordConn` 指定 SCRAM 算法时不要求已连接的服务端，允许将不含 NUL 的非法 UTF-8 序列作为原始 C 字符串字节传入。libpq 18.0、18.4、18.6 各四类派生检查退出 0；使用独立 PBKDF2/HMAC 核对两个派生键，不输出凭证。该验证不覆盖嵌入 NUL，也不证明任何部署已采用 libpq 生成凭证。

2026-12-01 核对批次 1、9、10、11、20。批次 1 调查见 `fbbde0c9f5a60859475d3fbdb3471c56da86379b`。批次 9、10 的 verifier 解析及 proof 校验分别见 `eabafb558ab079035399ffd21d36d817438ae15b` 和 `3f69c15d6af68fddc4dfeed23edd8b2b98803cb3`。批次 11 的共享账户导入及读取见 `d3449e3cc46f62a2f77fd3f292f34ba19fbecd14`。批次 20 的真实 libpq/TLS 夹具见 `cf5b8db44d76ffc84c640929402f386830351db4`，使用 PostgreSQL 18.6 参考端，覆盖普通口令、错口令、通道绑定及恢复。

最小接口核对：`pkg/session/runtime/control.rs` 的 `execute_create_user` 从 `AS` 读取并校验预计算 verifier，明确不接受该插件的 `BY` 口令输入。`pkg/privilege/privileges/privileges.rs` 的 `pg_scram_credentials` 从匹配账户读取该 verifier 并交给认证消费者。现有批次 20 夹具在目标端导入固定测试 verifier，在参考端通过临时角色生成凭证。源码、计划与仓库文档检索未找到 AsterSQL 生产导入所配套的 verifier 生成方，或该生成方针对 PostgreSQL SASLprep、禁止序列和非法 UTF-8 原字节回退的字节契约。

## Decision Log

2026-12-02：先补可独立验证的兼容边界：通过 libpq 公开 API 派生测试 verifier，经现有共享账户 `AS` 导入，由真实 TLS 连接登录。独立计算校验派生用字节，不修改生产逻辑，也不把该可选生成路径当作部署已采用的证据。

2026-10-29：沿来源大计划15限定的单一行为拆分；复用共享内核，缺生产依赖则阻塞；不把开发认证升级为生产证据。实现选择和有依据的预算数值在此续记。

2026-12-01：按依赖门槛保留本卡。恢复执行需要共享凭证所有者确认生产导入实际使用的 verifier 生成入口，并提供上述字节策略及可用于隔离角色的调用方式。参考端单独生成的测试凭证只能验证该参考路径。

2026-12-01 续查：当前 HEAD 仍为 `cf5b8db44d76ffc84c640929402f386830351db4`。`git log cf5b8db44d..HEAD` 和共享凭证及 libpq 夹具路径的工作区核对均无后续变更。用 `rg` 检索 SCRAM 插件、SASLprep 和 verifier 生成接口，并以 `git log --all` 交叉检查口令字节策略相关提交，仍只找到共享账户导入、读取和 proof 校验。重新核对 `control.rs:5806`、`privileges.rs:511`、`pg_client_integration_test.rs:45`、`pg_security_libpq.py:381`，现有夹具的目标端导入与参考端生成仍各自独立。续查 `git diff --check` 退出 0，阻塞条件维持。

## Outcomes & Retrospective

2026-12-02 突破验证：槽位 2，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-2`。`cargo test -p astersql-server --lib pg15_scram_password_bytes -- --list` 退出 0，注册 1 个。系统 LibreSSL 构造的夹具在 SQL TLS 初始化报 `KeyMismatch`（退出 101，未到认证）；改用 PATH 优先 `/opt/homebrew/opt/openssl@3/bin` 后，libpq 18.4 执行 `cargo test -p astersql-server --lib pg15_scram_password_bytes -- --test-threads=1` 退出 0，1 个有效测试、24 个登录场景（四类字节 × 两种协议 × 成功、拒绝、恢复）。本机原有的无 TLS libpq 18.6 构建在第一次 verify-full 登录失败（退出 101），仅计入派生检查。`cargo test -p astersql-server --lib startup_auth_roundtrip -- --list` 退出 0，注册 1 个；`cargo test -p astersql-server --lib startup_auth_roundtrip -- --test-threads=1` 退出 0，1 个有效测试。`cargo fmt --all`、`cargo fmt --all -- --check`、`git diff --check` 均退出 0；`make lint` 在槽位 1（`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`）退出 0。

18.4 观察：TLS 后完成 SCRAM、服务端签名验证和启动就绪；错误口令只走到 proof 后的 `28P01`，无 ReadyForQuery 或客户端查询。恢复后共享账户授权查询返回 1（int4/OID 23）及 NULL（int4/OID 23），当前用户 OID 19。每轮活动会话、socket、worker 及连接 ID 回到零；隔离监听关闭，临时证书移除。仅修改测试，未引入生产性能变化；真实部署生成方仍未确认。

18.6 补验：使用本机 PostgreSQL 18.6 源码归档，在隔离临时目录以 `./configure --with-ssl=openssl --without-icu --without-readline --without-zlib` 和 `make -C "$src/src/interfaces/libpq" -j 8` 构建并通过 `otool -L` 确认 TLS 链接。仍在槽位 2，以 OpenSSL 3 生成证书、`PG_LIBPQ_LIBRARY` 选中临时 libpq，执行 `cargo test -p astersql-server --lib pg15_scram_password_bytes -- --test-threads=1` 退出 0，1 个有效测试、24 个登录场景（8 次成功、8 次 `28P01` 且未就绪或发查询、8 次恢复）。协议 3.0/3.2 均实际执行；授权结果、资源回收和证书目录清理断言均通过。这里的 18.4/18.6 指客户端 libpq，目标服务端是 AsterSQL，不是 PostgreSQL 参考服务端。

剩余门槛：现在已有经过两版客户端验证的生成方案，即显式指定 `scram-sha-256` 的 `PQencryptPasswordConn`，并用现有共享账户 `AS` 导入。生产凭证所有者仍需确认实际部署使用此方案，或给出其他生成入口供同一组字节断言复用。任务状态保留已阻塞，不把隔离夹具覆盖当作部署证据。

2026-12-02 复查：HEAD `7ed27c75345db3cf476a12b43674ad44c939873d` 已包含批次 21 的客户端签名拒绝测试。自批次 20 起，限定到共享凭证导入、读取及 SCRAM 认证夹具的提交只新增了该签名验证，未补齐生产 verifier 生成入口。`pkg/session/runtime/control.rs:5806` 仍仅接收预计算 verifier，`pkg/privilege/privileges/privileges.rs:511` 仅按账户策略读取并解析它；`pkg/server/testdata/pg_security_libpq.py:396` 的 PostgreSQL 临时角色生成路径不能替代生产来源。维持已阻塞，仅更新本卡；未运行 Cargo 测试、格式化或 `make lint`，未占用槽位，新增有效测试数为 0。恢复执行仍需生产生成入口、其字节处理契约及隔离角色调用方式。

已完成 WIP 静态核对，Ready 验收待依赖解除。`rustcodegraph status`、`rustcodegraph explore 'pg15_libpq_production_auth pg_security_libpq saslprep scram_verifier'`、前序 Git 提交与生产源码检查完成。`rg -n 'pg15_scram_password_bytes|password-bytes' pkg/server/pg_client_integration_test.rs pkg/server/testdata/pg_security_libpq.py` 退出 1，现有入口无该测试或模式。`git diff --check` 退出 0。

目标及相邻 Cargo 测试、`cargo fmt --all` 和 `make lint` 未执行，未领取槽位，未设置 Cargo 缓存路径，运行期有效测试数为 0。18.4 与 18.6 均无本批口令字节兼容证据，TLS 消息顺序、SQLSTATE、SQL 副作用、资源回收、恢复及性能均未采集。只有任务文件状态与证据更新，无提交。
