# 任务 59：DataGrip数据库模式刷新


批次：【批次 59】 依赖批次58

状态：已阻塞

目的：完成DG-DB/SCHEMA与辅助事务/角色模板对应的单一目录行为及当前证据。

来源任务：`.plans/2026-10-24-postgresql18-后续整体实施/14-目录权限可见性与内省链.md`；路线图第6章“图形客户端内省流程”的模块、目标、范围外、验收和后续细分正文。

预计会话范围：仅处理本文件所列一个行为链、必要局部接线和独立回归；源码理解集中在候选文件。上游能力缺失不转为建设子系统，客户端任务仅回放指定请求，不修所有暴露缺口。

## 文件


- 候选修改：`pkg/server/pg_catalog.rs`。
- 测试修改：`pkg/server/pg_datagrip_test.rs`，待新增测试函数`cat14_59`。现有`pkg/server/lib.rs`已注册模块`pg_datagrip_test`，无需新增test target。
- 若客户端需保存新脚本/冻结SQL，仅新增`pkg/server/testdata/cat14_59/`内对应实采产物，并从上述测试函数调用；本轮未创建这些文件。

## 上下文


静态基线为`de8e3180cfe4dae852b5d9d074eb2d0ca3c16bd3`。`CatalogQuery::parse_session_with_types`由Q/扩展路径消费；`Execution`复用单次schema快照。`provider_rows`当前pg_proc为有限静态表，pg_user直读mysql.user，不能当完整授权。

## 接口与依赖


大计划19精确客户端build和完整实采SQL；13相应对象/定义事实，UI最终通过不由模板回放推导。

依赖批次58。线性执行按编号1至66；每批仅本任务，共享pg_catalog、测试文件、cargo fmt、make lint和外部服务不并行。业务依赖只以上列为准；被阻塞时可按编号选择无该依赖的后续任务，但不得重叠执行共享写入或验证。依赖任务已删除时读取其完整提交SHA和保留证据，不能把删除当完成。

## 行为与边界


DG-DB/SCHEMA与辅助事务/角色模板：真实库及namespace身份、非owner权限、NULL/最大OID、Q及参数化重放，DDL刷新不使用假xmin/TSO或固定0。全套辅助模板逐项登记成功或具体缺口。

完整验收输入和逐字段目标以`docs/postgresql-18-core-compatibility-roadmap.md`第6章同名主题为准；上述验收ID映射的正常、边界、非法、NULL、恢复和清理均保留，不因拆分删减。词义：OID是本端对象或类型身份；ACL是带授权者/被授权者和grant option的权限事实；portal是一次扩展查询执行状态，不能与prepared语句混用。

工作目录为仓库根目录。先读根AGENTS.md、pkg/server/AGENTS.md与PLANS.md；目标包有doc.go时必须读取（本轮server/privilege未找到）。导航先用skills/rustcodegraph/SKILL.md，核对索引新鲜度。涉及DDL行为先读docs/agents/ddl/README.md；用现有共享元数据和工厂，不扩建上游子系统。

保留PingCAP版权，修复可用Rust文件顶部保留或添加`// Copyright 2026 AsterSQL.`。Rust测试只放独立测试文件。外部依赖需独立上游提交打tag并统一引用，不允许vendor/third_party/本地patch。源码范围不能因阻塞自动扩大，缺上游接口只记录该任务阻塞及主责。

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


crate：`astersql-server`，`pkg/server/Cargo.toml`的lib入口为lib.rs、autotests=false，使用默认features，不新增feature。根workspace包含该crate。

失败验证测试：在`pkg/server/pg_datagrip_test.rs`新增`cat14_59`，经现有真实domain、ConcreteSessionDriver、PgService/Server及CatalogQuery入口验证上文行为；不得只断言mock返回值。测试先能编译，预期失败必须是本任务值/描述/授权/更新/拒绝边界断言不符，不是依赖编译错误。已正确实现则记录新增覆盖当前通过，不强改生产代码制造失败。

失败验证命令（完成测试后、实现前）：`cargo test -p astersql-server --lib pg_datagrip_test::cat14_59 -- --exact --nocapture --test-threads=1`。

通过验证命令（实现后同一输入断言）：`cargo test -p astersql-server --lib pg_datagrip_test::cat14_59 -- --exact --nocapture --test-threads=1`。

先运行`cargo fmt --all`再执行任何本阶段Rust验证。模拟只限无外部副作用的测试同步屏障/计数观测；权限以真实非root连接和GRANT/REVOKE验证，不能用root或mock身份代替。参考PG18.4/18.6分别保存完整构建信息；缺精确18.6就记录缺证，不降级目标。新测试不得因缺客户端/参考端静默skip或零用例成功。

客户端测试扩展已有`run_clients`/`run_jdbc`及服务关闭模式；外部程序版本/JAR散列、SQL/参数/描述、退出码需实际采集。若没有框架/版本选择，记录大计划19依赖，不擅自新增产品选择。非客户端任务不要求跑所有客户端套件。

## 步骤与里程碑


1. 确认上游接口和源码事实，将缺口写本任务。里程碑一：本行为有能执行的失败测试；保存完整命令、运行期断言失败及退出码。
2. 仅修改候选生产位置所需局部逻辑，复用真实来源和现有工厂。里程碑二：同输入通过且至少1个有效测试，邻近已有行为不回退。
3. 必要重构后重跑受影响测试。里程碑三：Ready适用检查与差异自审完成，按完成契约交接；不得通过新增常量、忽略测试、截断结果或放宽权限通过。

## 验证


WIP使用上述精确过滤命令，有效测试数至少1。Ready在WIP证据仍有效时复用，并运行`cargo fmt --all -- --check`、`make lint`、`git diff --check`。`.agents/skills/tidb-verify-profile/SKILL.md`本轮不存在，按AGENTS.md和docs/agents/testing-flow.md选择检查，不声称调用过缺失技能。

Bazel按根完整触发清单判断：新workspace、Bazel文件、Go增删改名/导入/顶层测试、Go依赖及工具链错误触发`make bazel_prepare`，须在构建测试前运行并保留生成元数据；纯Rust局部修改不据此默认触发。禁止默认`make bazel_lint_changed`。若确需Go测试按testing-flow判断failpoint并确保最终禁用，已有无关Go回归失败单列且不阻塞任务成功。

逐列记录实际值、NULL、OID/typlen/typmod、适用来源属性、text/binary、SQLSTATE及I/T/E事务状态；动态对象OID只比本端关联，不要求跨端数值相等。失败后Sync/必要ROLLBACK，再用已支持的恢复查询证明连接可用。真实已注册行为的拒绝不是成功实现证据；无原生对象策略明确要求拒绝的分支可按其目标验收。

## 幂等、恢复与清理


每轮使用任务专用临时库/对象名，记录成功创建项；先关闭statement/portal、回滚，再删除自己的对象与角色并关闭连接和临时服务。失败、中断也走清理；保留用户原有服务/数据。需要真实TiKV才按docs/rust/rust-postgresql-tikv-runbook.md和testing-flow后台启动并清理自有实例，不能默认重启用户服务；产物始终从领取槽位定位，子进程结束后才释放锁。秘密、认证载荷和DSN不得出现在证据。

## 完成


标记已完成前，保存文件/符号、行为断言、精确命令、退出码、有效测试数量、当前完整SHA、正确性/兼容性/性能风险及未验证项；Rust任务另记录实际槽位与绝对CARGO_TARGET_DIR。将证据摘要及提交SHA追加到`.plans/2026-10-29-postgresql18-目录权限可见性与内省链/接口与证据.md`相应任务条目，供删除任务文件后追溯；该文件仅在串行批次更新。

有实际代码/测试/配置/文档变更时使用`$git-commit`只提交本任务变更，排除无关工作区内容；只有编号文件状态更新或删除不单独提交。成功后按prompt删除本编号文件。因无关环境无法验证可标`已完成，待回归`并保留本文件及具体缺证，不宣称通过；缺必要实现/接口应标`已阻塞`，不能包装为环境问题。不得修改只读plan.md。

## 进度（Progress）


- [x] 核验批次 58 的提交、冻结请求和本任务需要的共享接口。
- [x] 三端诊断回放并复核 DDL、权限、OID 和事务恢复边界。
- [x] 复核显式数据库迁移路径，并以同一预备语句验证授权变更后的 namespace 版本。
- [ ] 共享事实到位后新增并运行正式 `cat14_59` 回归。
- [ ] Ready检查、自审及提交交接。

## 发现（Surprises & Discoveries）


2026-10-29：本轮仅计划，未运行本任务验证。已知接口限制见上文；后续仅在这里记录新发现及证据。

## 决策（Decision Log）


2026-10-29：选择复用共享事实与现有目录入口；另一方案是按客户端构造静态返回，会伪造权限/身份，因此不采用。功能缺口交主责，避免递归扩大范围。

## 结果（Outcomes & Retrospective）


2026-11-08，WIP 诊断基线 `2718d8b24abe3ad8f398bc85f19bdba5c9dd4073`。`git merge-base --is-ancestor 23343e1945f285488720892c82f7f4449cdc6b73 HEAD` 退出 0。已核对批次 58 的留存证据、DataGrip DB-251.26094.87/pgJDBC 42.7.13 实采，以及冻结文件 SHA-256 `db8a53aae38ea612daa9921ce0d1219860642a2ff06cded3d77162c8f27d833a`。大计划 19 提供的精确请求输入已具备，本批的产品行为仍受下列共享接口阻塞。

| 请求（冻结编号） | AsterSQL 观察 | PostgreSQL 18.4 和 18.6 观察 |
| --- | --- | --- |
| 当前会话身份（4） | 当前库、public、真实 reader 各返回 name/19，描述与参考一致 | 1 行 |
| 启动时间（5） | 1 行，numeric/1700，文本带 `.0` | 1 行，numeric/1700，文本为整数 |
| 锁与当前事务（6、7） | 空闲锁查询 0 行，bigint/20；当前事务返回 0。源码分别取原生 `tidb_trx` ID 与 `@@tidb_current_ts`，没有 PostgreSQL XID 事实 | 空闲锁查询 0 行，bigint/20；本轮当前事务样本为 760，数值随参考实例事务变化 |
| DG-DB（8） | 全量查询 `0A000`，要求显式迁移数据库 owner 或 policy。仅取当前夹具库的 owner/template/allowconn 成功，返回 reader 所在库的实际 owner、f/t；未迁移库仍在全量目录中 | 4 行，含 template0/1、postgres 和夹具库，使用真实 owner/policy；共享注释与 SQL NULL 均有 |
| DG-SCHEMA（9、21、22） | 各 3 行，`state_number` 全部 NULL，描述 int8/20、长度 8、来源 0/0；public 注释 NULL | 各 4 行，`state_number` 为 xid/28、长度 4、来源 2615/-2、typmod -1；public 有标准注释 |
| 角色与成员（13、14、23） | 角色投影 `0A000`，需要显式 role policy；空成员夹具结果 0 行且来源均为 0/0；非 owner `usesuper=f`，来源 0/0 | 角色 19 行，成员含 3 个内建边且来源 1261/3、1261/2、1261/5；`usesuper=f` 来源 12014/4 |
| Tablespace 与 ACL（15、16、32） | 分别 `0A000`：`t.xmin` 不支持、数据库 ACL 需要迁移、`t.lanacl` 不支持 | 文本分别 2、6、8 行；16 和 32 的全二进制输出均报 `42883`（aclitem 无 binary output） |

使用已注册的真实 Domain、ConcreteSessionDriver、Server 和 PostgreSQL listener，复用批次 58 的临时库和非 owner LOGIN 夹具。每端均完成 14 个冻结请求的 Q、扩展文本及扩展二进制共 42 次，另有 19 个边界和恢复观察。每条日志保留实际值/NULL、字段 OID/长度/typmod/来源/格式、命令标签、SQLSTATE 和 I/T/E。SQL 无参数的冻结模板保持原样，OID 参数边界使用独立探针。

同一 reader 在另一个连接提交 CREATE/DROP SCHEMA 后看到临时 schema 行出现和消失。真实 GRANT/REVOKE USAGE 令 `has_schema_privilege` 从 t 回到 f。产品新增行仍给 NULL xmin，参考端同一行有 xid。独立扩展探针绑定 oid/26 时，NULL 和 4294967295 均为零行并保留描述，4294967296 返回 `22003` 并经 Sync 回 I。产品事务内 DG-DB 返回 `0A000` 并由 T 进入 E，后续 SELECT 为 `25P02`，ROLLBACK 回 I，SELECT 1 成功。参考端 DG-DB 在 T 成功，ROLLBACK 后回 I。

主阻塞在共享 PG 目录事务及元数据。大计划 13 的命名空间和目录事实提供方需提供可追溯的 namespace XID 或先确定兼容策略，事务执行层需提供对应的 PG 事务身份与可见性。现有 `PgNamespaceFact` 只携带身份、owner、ACL 等信息，`CatalogColumnType` 没有 xid 编码，`pg_locks` 和 `txid_current` 的原生 TSO 不能充当 PG XID。数据库和角色事实提供方还需明确处理旧库及内建库的 owner/policy/ACL、共享注释和未迁移角色属性。改变目录门禁或填常量会掩盖缺失事实，因此本轮保留生产代码。性能风险尚未测量，正确性和兼容性风险集中在跨 DDL 的事务身份、全量目录读和旧数据迁移。

### 诊断命令与清理

以下命令从仓库根目录执行。诊断脚本和三端逐字段 JSONL 保存在 `/tmp/cat14_59.jFqjGX`，其中 `aster.jsonl`、`180004.jsonl`、`180006.jsonl` 各有 61 条。AsterSQL 临时脚本通过 PATH 包装在原测试退出前重放，原回归的退出码只证明夹具和批次 58 回归成功。第一次诊断因 Python 从 crate 目录启动、冻结文件使用相对路径而退出 101（1 项失败，未开始本批回放）。改用绝对路径后两轮 AsterSQL 诊断均退出 0（每轮 1 项既有回归通过）。

    bash /tmp/cat14_59.jFqjGX/stage.sh
    # 槽位内执行，退出 0
    cargo fmt --all
    cargo test -p astersql-server --lib pg_client_integration_test::cat14_58 -- --exact --nocapture --test-threads=1

    bash /tmp/cat14_59.jFqjGX/reference.sh /opt/homebrew/opt/postgresql@18/bin 180004
    bash /tmp/cat14_59.jFqjGX/reference.sh /Users/Shared/work/dir/data/software/postgresql-18.6-reference/install/bin 180006
    # 两端各退出 0
    git diff --check

实际动态领取槽位 1，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`。全部 Cargo 和槽位产物使用进程结束后清理本任务锁，保留缓存。参考端使用私有 Unix socket 和 UTF8 临时集群，退出时均关闭并删除。18.4 Homebrew 为 aarch64-apple-darwin25.4.0 / Apple clang 21.0.0，postgres SHA-256 `9e120e78126eff196e43ac2c9485b7f0162c07d7902d04ee7add95bf073e10f4`。18.6 为 aarch64-apple-darwin25.1.0 / Apple clang 16.0.0，postgres SHA-256 `b1bb5425225d13f1b9265112da8662b2822fe643aee03fa415c1a37db8aabb2f`。

正式 `pg_datagrip_test::cat14_59`、提交和 Ready 检查尚未进行。未验证真实 TiKV、活跃 PG 锁 XID、目录规模性能和完整 GUI 刷新。无实现或交付提交，本文件保留以便共享接口到位后接续。

### 继续执行后的证据与恢复条件

2026-11-08 复查工作区。HEAD 仍为 `2718d8b24abe3ad8f398bc85f19bdba5c9dd4073`，server/session/meta/kv 没有新增实现差异。复用批次 58 的冻结 SQL 和隔离集群，在原有诊断上新增以下验证。

- **数据库可通过现有迁移恢复列表。** 在新建的隔离 AsterSQL 集群中，管理员分别对 `cat14_58_boot`、`mysql`、`sys`、`test` 成功执行 `ALTER DATABASE … OWNER TO root`、`ALTER DATABASE … IS_TEMPLATE false` 和 `ALTER DATABASE … ALLOW_CONNECTIONS true`。同一非 owner 连接随即用未改写的 DG-DB 得到五条真实记录，当前库排首且 owner 正确。原 `0A000` 可由显式迁移解决，无须修改目录门禁，也无需把旧库排除。持久共享注释仍缺事实，产品 `COMMENT ON DATABASE` 报 `0A000`，两套参考端执行后都能在 DG-DB 读到注释。
- **预备语句刷新已能看到新旧行，缺少真实版本。** Reader 在 DDL 前 Parse 一次，随后在同一连接逐次 Bind/Execute。独立管理员连接的 CREATE 和 DROP 使用户 schema 行出现及消失，三端的 schema OID 在 CREATE、GRANT、REVOKE 之间保持不变。两套参考端同一行的 `xmin` 样本依次为 768、770、771，列描述均为 xid/28、长度 4、来源 2615/-2、typmod -1。AsterSQL 同一行三次均是 NULL，列描述仍为 int8/20、长度 8、来源 0/0、typmod -1。参考端 `COMMENT ON SCHEMA` 更新注释且保留已有 `xmin`，产品语法入口返回 `42601`。
- **局部替代路径的边界。** 持久 `Namespace` 和传输用的 `PgNamespaceFact` 都没有行版本 XID。稳定 namespace OID 在上述授权变更中不变，全库 schema 版本与 KV TSO 则没有同一目录行的 PG 事务语义。只接 xid 类型或返回有类型 NULL 仍不能通过实际值断言。路线图对 CON-TEMPLATE 明确允许带偏差记录的可空状态提示，DG-SCHEMA 则要求真实 xid。现有权限、预备语句重执行和数据库迁移路径已可复用，缺口在共享事实与对应协议编码。

最小恢复条件是由目录事务和共享元数据主责提供已提交 namespace 行的 xid、事务查询可见的 PG XID，以及对应结果编码。数据库列表的非 owner 夹具可直接用上述显式迁移路径。共享对象注释和未迁移角色策略仍需依照各自能力契约提供来源或由验收方明确允许缺口。若验收方决定采用仅保证全量刷新的兼容模式，需先明确改写 DG-SCHEMA 与辅助事务模板的验收目标，再验证冻结客户端对该模式的行为。

本轮 WIP 在动态槽位 1 执行，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`。使用以下命令，脚本和原始输出保存在 `/tmp/cat14_59_resume.7QS1Wv`。

    bash /tmp/cat14_59_resume.7QS1Wv/stage.sh
    # 内部 cargo fmt --all 退出 0
    # 内部 cargo test -p astersql-server --lib pg_client_integration_test::cat14_58 -- --exact --nocapture --test-threads=1 退出 0，既有回归 1 项通过
    bash /tmp/cat14_59_resume.7QS1Wv/reference.sh /opt/homebrew/opt/postgresql@18/bin 180004
    bash /tmp/cat14_59_resume.7QS1Wv/reference.sh /Users/Shared/work/dir/data/software/postgresql-18.6-reference/install/bin 180006
    # 两个参考脚本均退出 0
    python3 /tmp/cat14_59_resume.7QS1Wv/check.py
    # 参考端 2 项断言通过，AsterSQL 1 项断言失败，退出 1
    git diff --check
    # 退出 0

AsterSQL 日志有 87 条观察，两套参考各有 74 条。复用了前轮的 61 项输入和断言，并分别增加 26、13、13 项观察。退出时已关闭预备语句和临时连接，服务和参考集群已清理，Cargo 槽位已释放且保留缓存。差分失败来自当前实现缺少必需行为，正式 `cat14_59` 和 Ready 检查待共享接口具备后执行。

### 2026-11-09 分布式影响核验

按用户限定，只有不影响分布式行为才实施 XID 接线。基线 `7fd947dc12faeea7504bc480f2d194d821606da1` 新增的 [目录行事务身份](../2026-11-09-postgresql18-目录上游事实/2-目录行事务身份.md) 是上游设计，仍未实现。当前 `pg_locks` 从 `information_schema.tidb_trx` 读取 `RUNTIME_TXN_INFOS`，该表是进程内存且按 Domain 过滤。`txid_current()` 读取原生事务时间戳，`age` 仅用负时间戳排序。任何保持原验收的实现都要有跨 SQL 节点的有序事务身份和活跃状态，并使节点异常退出后的可见状态与事务结果一致。分配或登记额外写入共享 KV、协调节点状态及读取远端活跃事务，均会影响分布式 PG 路径，即使底层 KV 提交与回滚协议可以保留。进程内编号和仅观察本节点活跃事务无法通过跨节点场景。

在隔离 AsterSQL 中以两个 writer 和一个非 owner reader 运行临时线协议探针，冻结请求 6 和 7 分别返回完整原生 TSO 与其取模结果，未读出同一个 PG 事务身份。正式三连接场景更早遇到另一处独立门槛，显式 BEGIN 内 CREATE SCHEMA 在 `pg_session.rs` 被 `0A000` 拒绝，状态从 T 到 E。ROLLBACK 后恢复 I，reader 未见新增行。仅补 `xmin` 结果类型无法让三连接事务场景通过。

验证在临时目录进行，未改生产代码和已注册测试。使用 `bash /tmp/cat14_59_distribution.WEWr4M/stage.sh`，动态槽位 1，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`。`cargo fmt --all` 退出 0，`cargo test -p astersql-server --lib pg_client_integration_test::cat14_58 -- --exact --nocapture --test-threads=1` 退出 0，既有回归 1 项通过，AsterSQL 三连接诊断保留 13 条观察。对该日志检查 CREATE 必须成功并留在 T 的断言实际失败，退出 1。`python3 /tmp/cat14_59_xid_contract.KdyOZu/probe.py` 在 PostgreSQL 18.6 退出 0，通过同一事务创建、跨连接可见性、提交顺序、活跃最旧 XID 与回滚断言。`git diff --check` 退出 0。槽位已释放并保留缓存。未执行 RealTiKV 多节点回归。

最小恢复条件是已有共享层交付可复用的集群 PG XID 和事务化 schema 写入，或明确允许新增 PG 专用的跨节点事务协调并纳入多节点验证。应在两个 SQL 节点共用 TiKV 的环境复用三连接断言，验证节点重启或断连清理、较新事务先提交、目录行原子发布，以及原 MySQL 和非 PG KV 路径的隔离。共享能力具备前保持 `状态：已阻塞`，保留任务文件。
