# 任务 60：DataGrip表列结构回归


批次：【批次 60】 依赖批次58

状态：已阻塞

目的：完成DG-TABLE/COLUMN/INDEX/INDEX-COL/CONSTRAINT对应的单一目录行为及当前证据。

来源任务：`.plans/2026-10-24-postgresql18-后续整体实施/14-目录权限可见性与内省链.md`；路线图第6章“图形客户端内省流程”的模块、目标、范围外、验收和后续细分正文。

预计会话范围：仅处理本文件所列一个行为链、必要局部接线和独立回归；源码理解集中在候选文件。上游能力缺失不转为建设子系统，客户端任务仅回放指定请求，不修所有暴露缺口。

## 文件


- 候选修改：`pkg/server/pg_catalog.rs`。
- 测试修改：`pkg/server/pg_datagrip_test.rs`，待新增测试函数`cat14_60`。现有`pkg/server/lib.rs`已注册模块`pg_datagrip_test`，无需新增test target。
- 若客户端需保存新脚本/冻结SQL，仅新增`pkg/server/testdata/cat14_60/`内对应实采产物，并从上述测试函数调用；本轮未创建这些文件。

## 上下文


静态基线为`de8e3180cfe4dae852b5d9d074eb2d0ca3c16bd3`。`CatalogQuery::parse_session_with_types`由Q/扩展路径消费；`Execution`复用单次schema快照。`provider_rows`当前pg_proc为有限静态表，pg_user直读mysql.user，不能当完整授权。

## 接口与依赖


大计划19精确客户端build和完整实采SQL；13相应对象/定义事实，UI最终通过不由模板回放推导。

2026-11-09 上游交接见 [目录上游事实子计划](../2026-11-09-postgresql18-目录上游事实/plan.md)。大计划 12 接 [目录行事务身份](../2026-11-09-postgresql18-目录上游事实/2-目录行事务身份.md)，大计划 13 接 [关系选项来源](../2026-11-09-postgresql18-目录上游事实/1-关系选项来源.md)及[索引注册与比较事实](../2026-11-09-postgresql18-目录上游事实/3-索引注册与比较事实.md)。三个接口有当前运行证据后，再用批次 58 的原始冻结 SQL 与实采绑定完成本任务的聚焦验收、Ready 检查、证据和提交交接。

大计划 13 的普通持久表选项来源已在 `0276226563d5ce7dd8dc556d6c3ba6654f486773` 落地。后续目录可读取同一快照的 `TableInfo::PostgreSQLStorageOptions`，空列表表示确认无显式选项，字段缺失表示未知。当前 `pg_class.reloptions` 仍待接入。目录行 XID 和索引注册事实尚无实现交付，因此本任务继续保持 `状态：已阻塞`。

依赖批次58。线性执行按编号1至66；每批仅本任务，共享pg_catalog、测试文件、cargo fmt、make lint和外部服务不并行。业务依赖只以上列为准；被阻塞时可按编号选择无该依赖的后续任务，但不得重叠执行共享写入或验证。依赖任务已删除时读取其完整提交SHA和保留证据，不能把删除当完成。

## 行为与边界


DG-TABLE/COLUMN/INDEX/INDEX-COL/CONSTRAINT：固定模板按真实参数回放，列号、复合索引/约束顺序与类型关联，NULL/最大OID、两个namespace参数分别绑定；改列/删建后无旧属性。仅回归既有提供器，发现独立缺口回交13而不扩写本任务。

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

失败验证测试：在`pkg/server/pg_datagrip_test.rs`新增`cat14_60`，经现有真实domain、ConcreteSessionDriver、PgService/Server及CatalogQuery入口验证上文行为；不得只断言mock返回值。测试先能编译，预期失败必须是本任务值/描述/授权/更新/拒绝边界断言不符，不是依赖编译错误。已正确实现则记录新增覆盖当前通过，不强改生产代码制造失败。

失败验证命令（完成测试后、实现前）：`cargo test -p astersql-server --lib pg_datagrip_test::cat14_60 -- --exact --nocapture --test-threads=1`。

通过验证命令（实现后同一输入断言）：`cargo test -p astersql-server --lib pg_datagrip_test::cat14_60 -- --exact --nocapture --test-threads=1`。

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

有实际代码/测试/配置/文档变更时使用`$git-commit`只提交本任务变更，排除无关工作区内容；只有编号文件状态更新或删除不单独提交。成功后按prompt删除本编号文件。因无关环境无法验证可标`待回归`并保留本文件及具体缺证，不宣称通过；缺必要实现/接口应标`已阻塞`，不能包装为环境问题。不得修改只读plan.md。

## 进度（Progress）


- [x] 核对批次 58 的提交、冻结来源和本任务的局部接口。
- [x] 在两个参考端及 AsterSQL 运行聚焦回放，保存运行期失败证据。
- [ ] 上游提供所需事实后，补齐局部接线并以同一组输入验证通过。
- [ ] Ready检查、自审及提交交接。

## 发现（Surprises & Discoveries）


2026-10-29：本轮仅计划，未运行本任务验证。已知接口限制见上文；后续仅在这里记录新发现及证据。

2026-11-08：实施基线为 `2718d8b24abe3ad8f398bc85f19bdba5c9dd4073`。批次 58 的冻结产物和回归提交 `23343e1945f285488720892c82f7f4449cdc6b73` 是当前 HEAD 的祖先，已核对留存证据。冻结文件 SHA-256 为 `db8a53aae38ea612daa9921ce0d1219860642a2ff06cded3d77162c8f27d833a`。本机 DataGrip DB-251.26094.87、JBR 21.0.7+9-895.130 和 pgJDBC 42.7.13 JAR SHA-256 `6e0e4cc2d8cae902084f8a2b18728b073a6fd9d1f87c9d8bff8f298c18185b93` 与批次 58 记录一致。大计划 19 所需精确请求输入已具备，本轮复用冻结实采，没有新触发 UI 内省。

大计划 13 的局部接口仅部分满足。现有 provider 提供可用的表、列、索引和约束关联，但 `pg_catalog.rs` 的 `pg_class` 字段绑定仍明确拒绝 `xmin` 和 `reloptions`，属性与约束的旧 `xmin` 槽给出 NULL。原生表模型的 TSO 和 Revision 缺少 PostgreSQL 目录行版本语义，结果类型也没有 xid/28。索引事实提交 `4b02f6cb34aad3766145896942636be3307cb8f1` 已提供已分析索引信息，但 `provider_rows` 仍拒绝 `pg_opclass` 和 `pg_opfamily`。索引内部类标识不足以提供操作符类、族、方法和列类型的注册关联。

## 决策（Decision Log）


2026-10-29：选择复用共享事实与现有目录入口；另一方案是按客户端构造静态返回，会伪造权限/身份，因此不采用。功能缺口交主责，避免递归扩大范围。

2026-11-08：使用临时 `pg_datagrip_test::cat14_60` 和真实 Domain、ConcreteSessionDriver、PgService、CatalogQuery 取得失败证据。独立集群中的 owner 创建夹具，真正的非 owner LOGIN 读者重放五条原始 SQL。Bind 采用实采 int8/20、逐参数二进制格式和默认文本结果，仅用本端实际 public OID 替换动态身份。Q 只替换参数标记。临时测试执行后撤回，复现源和逐字段记录保存在下文审计目录。阻塞涉及上游事务与持久元数据，保留目录门禁，避免以假 XID、虚拟 opclass 或返回空集通过。

## 结果（Outcomes & Retrospective）


### 运行结果

| 冻结请求 | PostgreSQL 18.4 / 18.6 | AsterSQL |
| --- | --- | --- |
| DG-TABLE（37） | 1 行，`table_state_number` 为 xid/28、长度 4、来源 1259/-2，无继承父子为 NULL | Q 与 Parse 都在 `t.xmin` 报 `0A000`，Sync 后 I |
| DG-COLUMN（48） | 2 行，属性号 1/2，类型 int4/23 与 varchar/1043，typmod -1/34，默认值为 NULL 与 `'ready'::character varying` | 2 行，列号、类型、typmod 和默认值相同。`column_state_number` 为 NULL，描述为 int8/20、长度 8、来源 0/0，参考为 xid/28、4、1249/-2。`dimensions_number` 为 int4/23、4、0/0，参考为 int2/21、2、1249/7。`table_id` 和 `options` 来源为 0/0，参考分别为 1259/1 和 1249/24 |
| DG-INDEX（49） | 4 行，复合索引按两个匹配的操作符类产生两行，`state_number` 为 xid/28、4、1259/-2 | Q 与 Parse 都在 `ind_stor.xmin` 报 `0A000`，Sync 后 I |
| DG-INDEX-COL（50） | 4 行，复合索引 `col_idx=1/2` 分别关联 `column_position=2/1`，`can_order=t` | Parse/Describe 成功，Q 与 Execute 报 `0A000`，原因为操作符族、类和访问方法注册事实不可用。Sync 后 I，随后 `SELECT 1` 成功 |
| DG-CONSTRAINT（51） | 2 行，复合唯一约束 `con_columns={2,1}`，`index_id` 匹配本端索引，`con_state_id` 非 NULL | 2 行，复合键顺序、索引身份和适用 NULL 匹配。`con_state_id` 为 NULL，`excl_operators_str` 描述为 text[]/1009，参考为 varchar[]/1015 |

三端均通过真实 GRANT 读到夹具表，REVOKE 后直接 SELECT 为 `42501`。AsterSQL 的 DG-COLUMN 与 DG-CONSTRAINT 在文本和二进制结果中返回 2 行。NULL 与最大 OID 保留描述并返回零行。DG-CONSTRAINT 单独替换左或右 namespace 参数也返回零行。负数和大于最大值的参数在 T 中返回 `22003`，Sync 后 E，后续 SELECT 报 `25P02`，ROLLBACK 后 I，`SELECT 1` 成功。另一个连接改名后，原准备语句的 DG-COLUMN 返回 `id,label`，删表后两条查询均零行，重建后返回新表 OID、新索引关联及 `id,note`。另外三条仍受上述门禁影响。两个参考端的五条准备语句都看到删表后的零行和重建后的结果。

### 验证命令与清理

使用 WIP 聚焦验证定位既有行为差异。两个参考端分别完成一次带断言的五请求工作流，各有 148 条协议观察，逐字段回执相同。AsterSQL 有 95 条协议观察，聚焦测试 1 项有效、1 项失败，失败来自运行期契约断言。完整 `pg_config`、服务端版本、字段描述、SQLSTATE、I/T/E、原始 text/binary 值及 NULL 记录保存在 `/tmp/cat14_60.PDsyws` 的 `180004.log`、`180006.log`、`aster.log`。同目录的 `probe.py`、`diagnostic.rs` 和阶段脚本保存复现入口。

    git merge-base --is-ancestor 23343e1945f285488720892c82f7f4449cdc6b73 HEAD  # 0
    shasum -a 256 pkg/server/testdata/cat14_58/requests.json  # 0
    bash /tmp/cat14_60.PDsyws/reference.sh /opt/homebrew/opt/postgresql@18/bin  # 0
    bash /tmp/cat14_60.PDsyws/reference.sh /Users/Shared/work/dir/data/software/postgresql-18.6-reference/install/bin  # 0
    bash /tmp/cat14_60.PDsyws/stage.sh  # 101，包含以下两个命令
    cargo fmt --all  # 0
    cargo test -p astersql-server --lib pg_datagrip_test::cat14_60 -- --exact --nocapture --test-threads=1  # 101，0 通过、1 失败、0 忽略
    python3 /tmp/cat14_60.PDsyws/summarize.py  # 0
    git diff --check  # 0

18.4 Homebrew 为 aarch64-apple-darwin25.4.0 / Apple clang 21.0.0，postgres SHA-256 `9e120e78126eff196e43ac2c9485b7f0162c07d7902d04ee7add95bf073e10f4`。18.6 为 aarch64-apple-darwin25.1.0 / Apple clang 16.0.0，postgres SHA-256 `b1bb5425225d13f1b9265112da8662b2822fe643aee03fa415c1a37db8aabb2f`。

实际动态领取槽位 1，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`。先关闭 portal、statement 和连接，再关闭自有 AsterSQL 监听器，清理本轮库和角色并关闭 Domain，最后确认监听不可连接。两个参考实例使用私有 Unix socket，均已关闭并删除数据目录。槽位使用进程退出后释放锁，保留缓存。工作区仅更新本任务文件，源码和测试已恢复，`plan.md` SHA-256 仍为 `3b314c2b6914665de82a6be9319b8797375c2088b2d14deae0fbd1dac7414edd`。无交付提交，未进入 Ready lint 或格式复检，无 Bazel 准备触发项。

### 恢复条件

大计划 13 的共享目录和大计划 12 的事务主责需提供关系、属性与约束的已提交目录行版本及 xid wire 支持，并接入已支持关系所需的真实存储字段。索引目录主责需提供冻结请求所用操作符类、族、方法、排序规则及列类型关联。接口到位后恢复独立回归，补齐 `attndims`、投影来源和 varchar[] 描述的局部接线，并以同一组输入复验。当前兼容性风险集中在依赖版本提示的增量刷新及索引内省，未验证完整 DataGrip UI、真实 TiKV、并发 DDL 或大目录性能。

### 继续执行后的局部接线与替代路径验证

2026-11-08 复查时 HEAD 仍为 `2718d8b24abe3ad8f398bc85f19bdba5c9dd4073`，server、domain、session、meta 和 KV 没有新增实现差异。重新验证批次 58 的提交祖先关系与实采文件散列，复用上面的两版参考端构建和回执。以下临时原型和分离探针使用同一隔离夹具、真实非 owner 连接，验收仍执行原始冻结 SQL 和原断言。

- **列与约束的描述可局部修正。** 原型将 `attndims` 接到现有 int2 wire 类型，补齐 `attndims`、`attfdwoptions` 和直接 CTE 列的来源，并在保留显式 varchar 转换后复用现有 varchar[] 编码。最终 DG-COLUMN 在文本和二进制结果中仅余 `column_state_number` 的描述差异，实际值仍为 NULL。DG-CONSTRAINT 的 18 列描述与参考一致，最后一列为 varchar[]/1015、typmod -1，文本空数组和二进制的空数组元素 OID 1043 均与参考一致。`con_state_id` 仍为 NULL。路线图允许部分约束模板明确记录可空状态提示，即使这一分支按该策略处理，表、列和索引的完整目标仍未满足。
- **表查询有独立于 XID 的关系字段门槛。** 仅在诊断副本去掉 `t.xmin` 后得到 `0A000 unsupported catalog column t.reloptions`。再去掉 `t.reloptions` 后，真实非 owner 读者得到一行，能读到本端表 OID、owner、heap AM 和无父子关系的 NULL。该诊断证明其余事实可复用。冻结 DG-TABLE 仍要求真实关系行 XID 和适用的存储选项，不能将两个投影删去或将原生 TSO/Revision 当作 PostgreSQL XID。
- **索引已有键顺序、整数类标识和默认排序规则，缺少可连接的注册事实。** DG-INDEX 的诊断副本只去掉 `ind_stor.xmin`，仍因操作符类注册报 `0A000`。在原 varchar/int 复合键上，`pg_index.indkey` 正确返回 `2 1`，请求 `indclass/indcollation` 时报告缺辅助身份。另建纯整数索引后，单独查询返回 `indkey=1, indclass=1978, indcollation=0`，但该索引 JOIN `pg_opclass` 仍返回注册事实 `0A000`。同一连接能从 `pg_collation` 读到 `100/default`，该记录尚不足以确定 varchar 键实际采用的排序规则与操作符类。改变夹具列类型或用常量补一条注册行不能保留冻结输入所需事实。

本轮三个原型阶段均用动态槽位 1，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`。第一轮索引诊断误将辅助字段作为已支持字段，收到能力拒绝后将键序和辅助字段探针分开。第二轮识别到 varchar[] 复用了原生长度 64，导致 typmod 68，第三轮将未约束长度传给现有编码器后得到正确的 -1。三轮 `cargo fmt --all` 都退出 0，精确回归各运行 1 项、各失败 1 项、均退出 101。最终轮的 106 条协议观察显示失败集中于真实目录行版本及索引注册；两个参考端已有的 148 条回执仍相同。原型、诊断测试和临时服务已清理，所有槽位使用进程已退出，锁已释放，缓存保留。复现材料在 `/tmp/cat14_60_resume.WLbsHp`，最终日志 SHA-256 为 `2b5687ca4c40979ce1dcfcf03b3677fee2d99fe5f14f37d09669ffd820ae7d83`。

    bash /tmp/cat14_60_resume.WLbsHp/stage.sh prototype  # 三次，均 101
    cargo fmt --all  # 阶段内，三次均 0
    cargo test -p astersql-server --lib pg_datagrip_test::cat14_60 -- --exact --nocapture --test-threads=1  # 阶段内，三次均 101
    python3 /tmp/cat14_60_resume.WLbsHp/compare.py  # 0
    git diff --check  # 0

最小恢复条件仍为上游可消费接口。关系、属性和完整约束版本需要共享目录的真实 PostgreSQL 行 XID、快照可见性和 wire 描述，关系还需要可证明的实际选项或无选项事实。索引侧需要给现有整数键及实采 varchar 键提供可连接的真实注册和比较规则关联。若改验收为受限全量刷新，需要验收方明确调整真实 SQL、状态字段及索引覆盖的契约。当前未进入 Ready 或提交阶段，只有本编号文件新增阻塞证据。


### 2026-11-12 当前上游交付复核

执行基线 `953c2adf2747c088b8ecd224f7dd8587eaf8ac07`。本轮仅复核恢复前提，状态仍为已阻塞；未修改生产代码、测试或只读 plan.md，未重跑旧临时原型。工作区原有 PG事务身份与DataGrip刷新批次 2–7 编号文件删除属于其他工作，未触碰。

此前“没有 xid wire 支持”的描述已被后续交付部分替代：共享持久 PG XID 分配已由 `67a4a87dbf7776c8149ac0646271f105d4c18b9e` 提供，namespace 持久版本及 xid wire 由 `bc4bd8c917838291909a88ec1b9fdd9269839fa3` 提供；DataGrip 类型发现修复为 `ced54074d228dc9371924f2dc17f00185dc4d3fb`。这些交付的运行证据见 `../2026-11-09-postgresql18-PG事务身份与DataGrip刷新/证据.md`。后续目录行版本主责必须复用现有分配器和编码，不能再次建设。namespace 的通过证据不代表关系、属性、索引关系或约束已持久化逐行版本。

当前源码仍确认两项必要上游接口缺失：`pkg/server/pg_catalog.rs:8530` 的 `column_catalog_field` 明确拒绝 pg_class.xmin/reloptions；pg_attribute.xmin 和 pg_constraint.xmin 仍绑定旧 int8 槽（8684/8668），不具备本任务要求的逐行 xid 来源。`provider_rows` 在 4201–4207 对 pg_opfamily/pg_opclass 明确返回注册事实不可用。TableInfo::PostgreSQLStorageOptions 已存在，但目录尚未消费。上游 `目录上游事实/2-目录行事务身份.md`、`3-索引注册与比较事实.md` 均保留未开始和待验证状态，没有对应行为通过交接。最新 DataGrip 数据库/模式刷新证据明确将 37/48/49/50/51 留给任务 60，未宣布这些请求通过。

复核命令：`~/.rustcodegraph/bin/rustcodegraph status`、`node column_catalog_field --file pkg/server/pg_catalog.rs`、`node --file pkg/server/pg_catalog.rs --offset 3060 --limit 100` 及相关提交历史/上游证据读取均完成；索引已有 11954 个文件，定位结果用当前源码搜索交叉核对。`git merge-base --is-ancestor 23343e1945f285488720892c82f7f4449cdc6b73 HEAD` 退出 0；`shasum -a 256 pkg/server/testdata/cat14_58/requests.json` 退出 0，散列仍为 `db8a53aae38ea612daa9921ce0d1219860642a2ff06cded3d77162c8f27d833a`；`git diff --check` 退出 0。

本轮未领取 Cargo 槽位、未运行 Cargo/Ready/make lint，新增有效测试数 0；这是恢复前提审查，不构成新的运行期回归通过证据。正确性和兼容性风险仍为增量刷新版本及复合索引内省；未测 GUI、真实 TiKV、并发 DDL 或性能。按本任务范围约束，不能在此扩建目录版本与索引比较子系统。下一步先完成目录上游事实任务 2、3 的独立行为验证与交接，再恢复同一冻结输入及原验收断言；本编号文件保留，不因 namespace 已完成而删除或标成功。仅更新编号任务的阻塞事实，不单独提交。
