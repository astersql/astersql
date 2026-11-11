# 任务 61：DataGrip定义与依赖回归


批次：【批次 61】 依赖批次58

状态：已阻塞

目的：完成DG-VIEW/SEQ/OWN及函数源码对应的单一目录行为及当前证据。

来源任务：`.plans/2026-10-24-postgresql18-后续整体实施/14-目录权限可见性与内省链.md`；路线图第6章“图形客户端内省流程”的模块、目标、范围外、验收和后续细分正文。

预计会话范围：仅处理本文件所列一个行为链、必要局部接线和独立回归；源码理解集中在候选文件。上游能力缺失不转为建设子系统，客户端任务仅回放指定请求，不修所有暴露缺口。

## 文件


- 候选修改：`pkg/server/pg_catalog.rs`。
- 测试修改：`pkg/server/pg_datagrip_test.rs`，待新增测试函数`cat14_61`。现有`pkg/server/lib.rs`已注册模块`pg_datagrip_test`，无需新增test target。
- 若客户端需保存新脚本/冻结SQL，仅新增`pkg/server/testdata/cat14_61/`内对应实采产物，并从上述测试函数调用；本轮未创建这些文件。

## 上下文


静态基线为`de8e3180cfe4dae852b5d9d074eb2d0ca3c16bd3`。`CatalogQuery::parse_session_with_types`由Q/扩展路径消费；`Execution`复用单次schema快照。`provider_rows`当前pg_proc为有限静态表，pg_user直读mysql.user，不能当完整授权。

## 接口与依赖


大计划19精确客户端build和完整实采SQL；13相应对象/定义事实，UI最终通过不由模板回放推导。

依赖批次58。线性执行按编号1至66；每批仅本任务，共享pg_catalog、测试文件、cargo fmt、make lint和外部服务不并行。业务依赖只以上列为准；被阻塞时可按编号选择无该依赖的后续任务，但不得重叠执行共享写入或验证。依赖任务已删除时读取其完整提交SHA和保留证据，不能把删除当完成。

## 行为与边界


DG-VIEW/SEQ/OWN及函数源码：真实视图定义、独立序列参数、identity拥有边和函数反解；独立序列OWN空与identity必须有边分开。缺identity夹具能力保留准备失败，无伪源码或假拥有关系。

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

失败验证测试：在`pkg/server/pg_datagrip_test.rs`新增`cat14_61`，经现有真实domain、ConcreteSessionDriver、PgService/Server及CatalogQuery入口验证上文行为；不得只断言mock返回值。测试先能编译，预期失败必须是本任务值/描述/授权/更新/拒绝边界断言不符，不是依赖编译错误。已正确实现则记录新增覆盖当前通过，不强改生产代码制造失败。

失败验证命令（完成测试后、实现前）：`cargo test -p astersql-server --lib pg_datagrip_test::cat14_61 -- --exact --nocapture --test-threads=1`。

通过验证命令（实现后同一输入断言）：`cargo test -p astersql-server --lib pg_datagrip_test::cat14_61 -- --exact --nocapture --test-threads=1`。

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


- [x] 接口/来源与范围核验。
- [x] 完成失败验证及 PostgreSQL 18.4/18.6 差分诊断，定位上游缺口。
- [ ] Ready检查、自审及提交交接。

## 发现（Surprises & Discoveries）


2026-10-29：本轮仅计划，未运行本任务验证。已知接口限制见上文；后续仅在这里记录新发现及证据。

## 决策（Decision Log）


2026-10-29：选择复用共享事实与现有目录入口；另一方案是按客户端构造静态返回，会伪造权限/身份，因此不采用。功能缺口交主责，避免递归扩大范围。

## 结果（Outcomes & Retrospective）


2026-11-08：在基线 `2718d8b24abe3ad8f398bc85f19bdba5c9dd4073` 执行。批次 58 的冻结与回归提交 `23343e1945f285488720892c82f7f4449cdc6b73` 及其 45、52 依赖提交 `1df8e9f380490e1a9f0ffc79a992bc512ddbad95`、`d6701f9b4e0d2f2afff293cf0f426e18bef2c8f9` 均为 HEAD 祖先。查阅批次 58 留存证据，DataGrip 2025.1.3 / DB-251.26094.87、pgJDBC 42.7.13 的 35/58/60/61 号实采输入已齐备。本轮按原文代发，只把参数替换为各端 public 的实际 OID。Parse 参数保留 int8/20、Bind 保留二进制格式 1、默认结果文本。源冻结文件 SHA-256 为 `db8a53aae38ea612daa9921ce0d1219860642a2ff06cded3d77162c8f27d833a`。这是大计划 19 的本任务局部输入证据，完整 UI 验收仍由大计划 19 承接。

| 冻结请求 | PostgreSQL 18.4 / 18.6 | AsterSQL |
| --- | --- | --- |
| DG-SEQ（35 / 51250124） | 独立序列一行，参数 7/3/1/100/5/true，owner 为实际创建角色。版本字段 xid/28、长度 4、来源 1259/-2、typmod -1，样本 763；owner 列的实采类型为 name/19（路线图表格写 text/25，未改原 SQL）。identity 内部序列能按同一 ID 查到 1/1/1/9223372036854775807/1/false。 | 原 SQL 的 Q 和 Parse+Describe 都在 `cls.xmin` 报 `0A000 unsupported catalog column cls.xmin`，Sync 后 I，SELECT 1 成功。独立探针从真实 `pg_sequence` 读到同样参数，独立序列本端 OID 1073742182；诊断投影不能替代冻结请求。 |
| DG-VIEW（58 / 51250147） | 初始为真实 SELECT id、note FROM dg_doc；删除后零行，重建后只含 id 并有新 OID。 | 真实视图 OID 1073742180；返回 `SELECT "id" AS "id", "note" AS "note" FROM "public"."dg_doc"`，两端格式不同。相同 prepared statement 在撤销底表 SELECT 后仍能读定义，底表直读为 42501；删除后零行，重建后只含 id、OID 1073742188。描述同参考：18/26/25，来源 1259/18、1259/1、0/0。 |
| 函数源码（60 / 51250149） | 创建 SQL 函数后返回本端 OID、`a integer`、`integer`、SQL NULL、`SELECT a + 1`；删除后零行。 | 空 public 中描述匹配（26/25/25/25/25，首末来源 1255/1 与 1255/26），零行。真实 SQL 函数夹具的 CREATE 在准备阶段返回 `0A000 PostgreSQL user functions are unsupported`，I；回放仍零行，SELECT 1 成功。零行仅证明无此对象时的行为，未验证已注册用户函数源码。 |
| DG-OWN（61 / 51250150） | 独立序列零行，identity 创建后返回其序列 OID、表 OID、列号 1，删除表后恢复零行。 | 同行为。本端样本 1073742186 / 1073742184 / 1；同一序列 OID 经 `pg_get_serial_sequence` 与 `pg_sequence` 闭环，`pg_depend.deptype=i`、`pg_attribute.attidentity=a`。描述为 26/26/23、长度均为 4、来源 2608/2、5、6。 |

使用真实 Domain、ConcreteSessionDriver、PgService 和 CatalogQuery 的临时 `pg_datagrip_test::cat14_61`，分别用真实 owner、非 owner reader 连接；root 只做夹具初始化。可准备的冻结请求均比较 Q、扩展文本/二进制绑定、两种结果格式解码后的值和 NULL。NULL 和最大合法 OID 零行，描述保留；越界参数在有匹配候选行的夹具中为 22003，事务 T→E，后续请求为 25P02，ROLLBACK→I 后 SELECT 1 成功。首次参考探针在删除 identity 后测试 OWN 越界，参考端没有候选行、未求值 cast，返回 SELECT 0 / T；移到仍有拥有边时再测。首次 AsterSQL 探针使用未支持的 `DROP SEQUENCE IF EXISTS` 清理，改用夹具已创建的 `DROP SEQUENCE` 重跑。最终失败来自测试末尾的两个验收差异，非编译或清理失败。

WIP 验证用于定位行为阻塞。精确命令及退出状态：

    cargo fmt --all  # 两轮均 0
    cargo test -p astersql-server --lib pg_datagrip_test::cat14_61 -- --exact --nocapture --test-threads=1  # 两轮均 101；最终 1 项有效，0 通过、1 失败
    bash /tmp/cat14_61.Dfmh9C/reference.sh /opt/homebrew/opt/postgresql@18/bin  # 最终 0，1 组带断言回放、149 条协议观察
    bash /tmp/cat14_61.Dfmh9C/reference.sh /Users/Shared/work/dir/data/software/postgresql-18.6-reference/install/bin  # 最终 0，1 组带断言回放、149 条协议观察
    git diff --check  # 0

两轮动态领取槽位 1，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`。各阶段退出后释放本任务的锁，保留缓存；临时 Rust 测试已撤除。参考端的私有服务、数据目录已删除；AsterSQL 测试关闭 prepared statement、连接和监听器并清理本轮库、对象与角色。没有 Go 或 Bazel 变更，未触发 Bazel 准备；未交付代码，未运行 Ready 的 lint 和格式复核。

完整取证与复现脚本在 `/tmp/cat14_61.Dfmh9C`：`stage.sh`、`test.rs`、`probe.py`、`wire.py` 及冻结请求副本。最终 `aster.log` 有 124 条协议观察，SHA-256 `aa3686202a9ee19193ad000d7123413d9b20f59d023478293b4bd874461b72a9`。参考端 `180004.log` 和 `180006.log` 内保存 `pg_config`、二进制 SHA-256、完整构建、字段和值。18.4 Homebrew 为 aarch64-apple-darwin25.4.0 / Apple clang 21.0.0，18.6 为 aarch64-apple-darwin25.1.0 / Apple clang 16.0.0。最终参考日志 SHA-256 分别为 `73f53aefaefd4e3766ea8722be5a0b1bd0ac058599e580a644957d90b45cb052`、`f2ab4e3002e3b0ce217bcaef6f6d6d14ab541a7b34ef38bc41cec73000a68799`。

最小恢复条件：大计划 13 的共享目录事实与大计划 12 的事务接口提供 `pg_class` 关系行的真实 PostgreSQL xmin、快照可见性及 xid 结果编码，然后在现有 catalog 路径接入。函数源码的非空分支需要大计划 7/8 的用户 SQL 函数注册、语言与持久源码事实；现有有限内建函数反解和公开目录零行不覆盖此分支。不得用原生 TSO、固定值或人工源码补齐验收。正确性与兼容性风险集中在目录版本驱动的增量刷新和已注册函数源码；真实 DataGrip UI、TiKV、并发 DDL 和大目录性能未验证。无交付提交；只保留本任务的阻塞记录。

### 2026-11-08 恢复审计

重新核对工作区与可用 Git 历史，HEAD 仍为 `2718d8b24abe3ad8f398bc85f19bdba5c9dd4073`。复用批次 58 的原始请求与参数格式。原请求的断言保持，额外探针用于隔离各自的阻塞。

- **序列只缺版本投影。** 仅在独立诊断副本移除首个 `cls.xmin` 投影，保留原 JOIN、参数、其余十列和 owner 解析。真实非 owner 连接在三端均读到本端序列 OID、`dg_doc_s`、`bigint`、`7/3/1/100/5/true` 和 `cat14_61_owner`，十列描述逐字段匹配冻结记录。未改动的 DG-SEQ 在 AsterSQL 的 Q 与 Parse 仍返回 `0A000`。在两套参考端，固定同一个序列 OID，`nextval` 和回滚的 `ALTER SEQUENCE` 之后 `xmin` 均仍为 763。提交修改 increment 后为 767，提交恢复原 increment 后为 768。用当前序列值、对象 OID 或序列声明的散列无法复现此变化。历史实现的 `pg_class.xmin` 只返回 NULL，`3647d410ed23d7760af3fba21cfb4decbf7ebdfc` 明确设立了能力门禁。当前 `class_rows` 消费的模型提供 TSO 与 Revision，`txid_current` 读取本会话的 `@@tidb_current_ts`，`CatalogColumnType` 未提供 xid/28。旧实现、查询时的事务或现有字段均无法提供该关系行版本。
- **现有反解覆盖已知内建函数。** 真实非 owner 通过 `pg_proc` 取 `pg_get_function_result` 的本端 OID，反解得到 `internal / oid / text / NULL / pg_get_function_result`，三端一致。真实用户函数夹具仍返回 `0A000`。`pg_extension_declarations` 暴露已注册回调，但 `pg_proc` 投影沿用 `internal` 语言，冻结请求明确过滤该语言。声明中的 `implementation` 是回调实现标识，现有反解只查 `FUNCTION_INTROSPECTION`。将回调语言改为 SQL 或将标识当成 SQL 源码会改变语义。需要真实 SQL 语言、已绑定签名和持久定义的接口。
- **相邻验证。** 现有 `pg_introspection_relations_live` 通过。现有 `pg_introspection_functions_live` 在无生产修改的基线上失败于 [pg_catalog_test.rs:2453](../../pkg/server/pg_catalog_test.rs#L2453)，其查询将反解投影应用于整个 `pg_catalog`，执行返回 `0A000`。此查询和本轮按实际内建函数名限定的探针是不同输入。保留该回归的原断言。它不改变冻结 DG-SEQ 与用户函数夹具的失败归因。

动态领取槽位 1，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`。验证记录为 WIP，阶段退出后已释放锁、保留缓存，临时 Rust 测试已撤除，两套参考实例已关闭并移除私有数据目录。

    cargo fmt --all  # 0
    cargo test -p astersql-server --lib pg_datagrip_test::cat14_61 -- --exact --nocapture --test-threads=1  # 101，1 项，运行期验收断言失败
    cargo test -p astersql-server --lib pg_catalog_test::pg_introspection_relations_live -- --exact --nocapture --test-threads=1  # 0，1 项通过
    cargo test -p astersql-server --lib pg_catalog_test::pg_introspection_functions_live -- --exact --nocapture --test-threads=1  # 101，1 项，运行期断言失败
    bash /tmp/cat14_61_resume.3NsPnd/reference.sh /opt/homebrew/opt/postgresql@18/bin  # 0，1 组回放、177 条观察
    bash /tmp/cat14_61_resume.3NsPnd/reference.sh /Users/Shared/work/dir/data/software/postgresql-18.6-reference/install/bin  # 0，1 组回放、177 条观察
    git diff --check  # 0

复现材料在 `/tmp/cat14_61_resume.3NsPnd`。最终 `aster.log` 有 126 条协议观察，SHA-256 `35e6427249da53d26d470783e79a24cb921fdc47a02aad6464b0a3a946a773e4`。本轮可准备请求继续验证真实视图、identity 依赖、权限、NULL 和恢复。Ready 与交付须等原请求具备真实验收条件。恢复仍需要上游发布真实关系行 xmin 和 xid wire 类型，以及可在现有目录反解入口消费的持久用户 SQL 函数定义。只更新本任务阻塞记录。

### 2026-11-09 客户端替代路径

在 `6a330cdc5d9ea98f8684bdc7845b55240bba6229` 上，以 DataGrip 2025.1.3 随附 JBR 21.0.7 和批次 58 的 pgJDBC 42.7.13 实际连接临时 AsterSQL。真实非 owner 的 `DatabaseMetaData` 能列出 schema、表、视图、独立序列、identity 序列、列和主键索引。SQL 控制台可以直接调用 `pg_get_viewdef`、查询 `pg_sequence` 获取定义及真实序列参数。JDBC `getFunctions` 返回 `42601 expected )`。该驱动的查询含 `substring(pg_get_function_result(p.oid) from 0 for 6)`，可供后续定位，尚未隔离到具体解析分支。DataGrip 界面和同步失败时的对象树行为尚未验证。

原始初次内省请求 35 中，增量过滤 `age(cls.xmin)` 已在注释内，而 `cls.xmin` 仍在投影中。因此仅关闭增量内省无法消除该已知查询的依赖。改用 JDBC 元数据是独立路径，可在隔离数据源验证对象树。原冻结验收仍需要目录事务身份与持久 SQL 函数定义。

WIP 临时诊断用槽位 1，`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`。运行 `cargo fmt --all` 与 `cargo test -p astersql-server --lib pg_datagrip_test::cat14_61 -- --exact --nocapture --test-threads=1`，均退出 0。这里的 1 项测试执行的是 JDBC 诊断脚本，其逐项报告成功和失败，不代表冻结请求验收通过。脚本与日志在 `/tmp/cat14_61_jdbc.y4kK1l`，日志 SHA-256 `d8fcd0b61b578e61cd2e75298761d5bad9c19696367372bcec856da2b790658f`。已清理临时实例、测试源码和槽位锁，保留缓存。
