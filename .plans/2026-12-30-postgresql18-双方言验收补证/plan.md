# PostgreSQL 18 双方言验收补证计划

目标是让同一 AsterSQL Server 上的 PostgreSQL 与 MySQL 请求留下可复核的值、状态、阶段、诊断和清理证据，交给[整体回归任务 20](../2026-10-29-postgresql18-整体回归分层交付/20-同进程双方言交替回归.md)消费。

## 范围和依据

从[大计划 20](../2026-10-24-postgresql18-后续整体实施/20-双方言共存与共享行为验收.md)和[路线图第 8 章](../../docs/postgresql-18-core-compatibility-roadmap.md)的共享函数、专属策略、同进程交替及各自交接段承接 25 项。任务编号与历史子计划和 docs/rust/pg20-coexist 下的说明对应。只修本场景的脚本、断言和有运行证据的最小局部接线。事务内核由大计划 12 负责，函数与类型依赖 7、8 和路线图第 3 章，协议依赖 16，资源预算、取消和关闭依赖 18。大计划 1 的证据字段按场景消费。遇到上游能力缺失记录精确接口和首个失败阶段，继续独立部分。完整子系统、通用差分平台、全停服、RealTiKV 和整体发布门槛在范围外。

静态基线为 08f434412c6e638fb60914344f44df5da19aabab 加工作区修改。该提交可只读查看历史目录 .plans/2026-10-29-postgresql18-双方言共存验收，当前目录已被删除，不恢复。现有测试入口位于修改中的 Rust 文件，脚本、部分依赖和说明尚未跟踪。每次执行前重新核对工作树和完整 SHA，缺文件先核实交付来源。首批 c84583fd558f6232fb400e19cfeb18aa0fe99a5c 与[首批证据](../../docs/postgresql-protocol-first-phase.md)仅作回溯。18.4 整数及其他 18.6 用例均不能抵扣本轮验证。

## 设计与分工

- 根 Cargo.toml 包含 pkg/server。该包关闭 autotests，由 pkg/server/lib.rs 的 cfg(test) 注册 pg_client_integration_test.rs。沿用现有 25 个测试、run_pg20_coexist_probe、pkg/server/testdata/pg20_coexist_common.py 的 CoexistHarness 与 MysqlWireClient，以及 pg16_libpq_common.py 的 libpq 和 RawPgWire。保留每项已有变体。直接执行 Python 文件缺少 Rust 建库、端口与屏障，不能替代测试。
- CreateAnalyzeSession 提供测试存储，start_client_server(domain.clone(), Some(0)) 开两个临时监听端口。沿 pkg/server/runtime.rs 的 ConcreteSessionDriver::open_ctx_with_dialect 到 run_session_worker 核实实际方言和工厂。new_for_test 先置 function_registry 为 None，须追踪实际解析与求值。连接 A、B 是独立 PG 物理连接，M 为同进程 MySQL 物理连接。禁止透明重连。必要时核查 pkg/session/plan_cache_runtime.rs 的 dialect_plan_cache_key。
- 第 1 项负责共用夹具的阶段、引用证据和清理接线。第 13 项负责 ABS 共用描述比较。第 22 至 25 项按顺序改同一 Rust 探针的屏障与回收分支。其他任务只写各自脚本、对应说明和独立局部断言。批次依赖仅要求所需共用改动已经交接，不因另一项独立参考环境缺证封锁无关工作。若实测指向同一生产文件，先确认写入归属，按受影响符号顺序交接。验证资源竞争单独排队。
- 规划假设是当前夹具可以达到这些路径。注册、注释、已有说明和脚本退出码都不足以证明通过。当前 Rust 只核 summary.json 的失败标志、正计数、去重后计数及清理错误。record_case 已提前去重，且 reference_info 可能只有版本。逐项区分本地行为、参考校准、完整差分和清理，保留缺证原因。

## 公共执行约定

使用已核实的技能 $do-task-plans。先读本文件、编号文件、根与目标目录 AGENTS.md、PLANS.md、docs/agents/testing-flow.md。按 rustcodegraph 技能核对索引新鲜度、实际调用者和相邻测试。图未覆盖时用 rg 限定源文件，禁止访问 *.rs.md。涉及 DDL 先读 docs/agents/ddl/README.md 和目标包已有 doc.go，夹具只用既有建库建表路径。所有 plan.md 和原始契约只读，进度、发现、决策、结果及时写入本项编号文件。

在当前目录和当前分支完成，不新建或切换分支，不另用 worktree。先核对已有修改归属，不回滚、覆盖或混交其他工作。常规可逆事项自主推进。新增辅助函数只在对应脚本内定义并由现有 main 调用，新增 Rust 测试仅挂在独立测试文件，修改生产逻辑同步补相邻测试。保持 Go 行为与测试意图，保留 PingCAP 版权，可用的 Rust 修复文件顶部保留或添加 // Copyright 2026 AsterSQL.。外部 Rust 依赖只用独立上游已提交发布的统一 Git tag，不用本地覆盖或复制。

## 真实输入和证据要求

1. 仓库根目录执行。准备 python3、可加载的 libpq 18 动态库路径 PG_LIBPQ_LIBRARY、隔离的 PG18_REFERENCE_DSN 和已冻结构建的 MYSQL8_REFERENCE_HOST、MYSQL8_REFERENCE_PORT 及适用认证环境。任务 18 单独使用 TiDB 参考。只用获准的测试实例及专用对象。保留 Python 断言，不开优化。记录真实 libpq 版本、协议协商、服务端构建及 server_version_num。目标 180006，180004 单列。精确参考缺失时可以采本地结果，完整差分保留缺证，不降级、不把未采字段视作相等。严禁记录 DSN、口令、认证载荷或取消密钥，包括异常和子进程输出。
2. 每轮重新分配证据目录，可让 PG20_EVIDENCE_DIR 保持未设置以使用探针的唯一默认目录。禁止复用旧 summary.json 或追加到旧 events.jsonl。记录实际路径、全 SHA、工作区差异标识、PID、端口、存储模式、会话 ID、角色、编码、时区、search_path、sql_mode、协议与实际隔离级别。原始脱敏事件与断言结论按能力、方言、case_id 和阶段关联。
3. 事务与对象验证使用唯一库 D、E，同名 t 的初态分别为 [(1,10)]、[(1,90)]。用 current_database、current_schema、目录来源和双向读写核对 public.t 对应 D.t，E.t 作哨兵。设置并回读 READ COMMITTED、M 的 autocommit=1 和 A 初始 I。每一步等上一响应完成，观察者发新的自动提交查询或重新 Bind。按阶段保存 SELECT id,v FROM 对应限定表 ORDER BY id 的完整有序结果，重置或 DROP 前先核对原状态。参考端分别用各自专用对象及独立会话校准同方言语义。
4. PG 保留 Simple、适用的 Parse/Describe/Bind/Execute/Sync、libpq 默认与 3.0、3.2 路径，MySQL 保留 COM_QUERY 和适用的 COM_STMT 路径。记录 SQL、参数值/类型/格式、命令标签、影响行数、值、NULL、行列数、PG 列名/OID/typlen/typmod/来源/格式/原始载荷、MySQL 列定义的类型/flags/charset/length/decimals/来源及警告。缺字段单列。错误保存首错、阶段、SQLSTATE、本端错误号、消息、I/T/E 或 MySQL 状态位，证明无伪成功帧和副作用。活连接按实际路径 Sync、必要时 ROLLBACK，再在原连接和另一入口做合法查询。
5. 在成功、失败和中断路径均解除本轮屏障，释放结果、portal、statement、子进程和连接，恢复预算与会话初值。断开后用独立连接核查回滚，事务外只清理登记创建的对象并确认消失。分别记录停服前资源回到基线的期限与实测数、关闭后双监听释放和清理错误。后续健康探针不能覆盖首错。已有证据说明内回填实际命令、槽位、路径、退出码、测试数、唯一完整场景数、断言数、失败/超时/跳过与原始证据索引。重试、别名、准备、元数据探测或单端参考不重复计入有效业务数。

## 验证和收尾

先用编号命令复现或补断言，再按同一输入和命令复验。遇到编译、配置或夹具失败，先处理本项最小接线，单列准备问题。若实际行为正确，保留覆盖和当前证据，无须制造失败。只验证受影响包和目标，不重复 check。根 AGENTS.md 优先于历史格式化和 Makefile 要求。Rust 只对修改文件用 rustfmt，按根 Cargo.toml 的 edition，不执行全仓格式化或默认 make、全量构建与测试。Cargo 槽位按每项所列规则领取。交给大计划 21 汇总已验证的场景和缺口，不另写重复验收器。

编号任务使用未开始、已完成、已阻塞、待回归四种状态。每个执行会话负责本项实现、接线、测试、提交和收尾。仅与修改无关的问题阻止验证时保留待回归，写明已有证据和重跑条件。必要能力或授权缺失且无法排障时保留已阻塞，写明尝试、所需输入和未运行项。对本项实际代码、测试、配置或说明变更使用 $git-commit 仅提交本次差异，未完成项如实说明。不可将开始前的未跟踪脚本或共用文件整份误提交，无法分离时保留记录。仅编号状态或删除不提交。取得当前完整证据且提交成功或无须提交后才标已完成并删除相应小任务文件，报告验证与下一步。保留大计划及覆盖表。
