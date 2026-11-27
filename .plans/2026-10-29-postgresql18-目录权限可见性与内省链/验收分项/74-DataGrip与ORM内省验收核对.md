# 任务 74：DataGrip 与 ORM 内省验收核对

审查日期：2026-11-27（Asia/Shanghai）。审查 HEAD：`c2e966d866d9418258f8be49e502ef4787dd24eb`；证据起点：`62acb09ad4f8ddf55dc8a7e892b1294d62bbf698`。源任务 58–64 的静态审查已完成，不代表客户端当前重跑通过，不修改来源大计划 14 的实施状态。

初始审查HEAD为 `0de8986dea43ed8fd3c744cef4e18888fdb5eec0`，期间其他分项提交推进至上述HEAD，差异仅其他验收文档；本报告静态检查按更新后的固定HEAD重核。

使用 Ready 文档范围；指定 `.agents/skills/tidb-verify-profile/SKILL.md` 缺失，按根 AGENTS.md 和[验收交接规则](../验收交接规则.md)执行。未修改生产、测试、路线图及只读 plan.md。RustCodeGraph status 退出 0、11965 文件；通过 explore/node 核对独立测试入口。已读 pkg/server/AGENTS.md，该包无 doc.go。本轮行为运行数为 0，未领取 Cargo 槽位。

## 契约、证据索引与完整提交

依据[路线图](../../../docs/postgresql-18-core-compatibility-roadmap.md)第 6 章同名主题：模块 4303–4341 行、范围外 4460–4467 行、验收 5281–5341 行、后续细分 5481–5489 行。请求组为 DG-DB/SCHEMA/TABLE/COLUMN/INDEX/INDEX-COL/CONSTRAINT/VIEW/SEQ/OWN；场景 ID 为 DG-PARAM/EMPTY、DG-LIVE、DG-OWN/ACL、DG-UI 及 ORM 的 O1–O4。字段目标和完整 SQL 沿正文，不另造通过 ID。

证据入口缩写：

- E：[接口与证据](../接口与证据.md)。62/63/64 在 24676/24748/24795 行，58/59/60/61 在 24829/24881/24898/24910 行起；用标题复查，后续编辑可能改变行号。
- D59：[PG 身份与 DataGrip 刷新证据](../../2026-11-09-postgresql18-PG事务身份与DataGrip刷新/证据.md)，任务 8（约 377–450 行），含核心/辅助请求表、完整命令及失败归因。
- D60：[表列内省解阻证据](../../2026-11-13-postgresql18-表列内省解阻/证据.md)，任务 8（435 行起），含八项上游完整 SHA、两次生产红灯、portal 接线依据及三端回执。
- D61：[定义依赖统一验收证据](../../2026-11-27-postgresql18-定义依赖解阻/证据.md)，前置六项、四请求字段表、Ready 命令和失败归因。
- F58–F64：仓库 `pkg/server/testdata/cat14_58/` 至 `cat14_64/`；58/62/63/64 的独立入口在 `pkg/server/pg_client_integration_test.rs::cat14_<编号>`，59/60/61 在 `pkg/server/pg_datagrip_test.rs::cat14_<编号>`。62/63/64 当前入口行号 314/989/1044，59 为 1274。入口及脚本记录连接、对象、角色、statement 和服务清理。

| 来源任务 | 完整实现/回归 SHA | 后续覆盖及证据边界 |
| --- | --- | --- |
| 58 | `23343e1945f285488720892c82f7f4449cdc6b73` | E58/F58：真实 IDE 请求采集与来源冻结，DG-OWN 局部回放；十组初始诊断不算十组通过。 |
| 59 | `ced54074d228dc9371924f2dc17f00185dc4d3fb` | E59/D59/F59：历史库/schema 链通过；D61 相邻检查失败，不能给当前全绿结论。 |
| 60 | `750e5723d90fee6e81594155626fe4939f149624` | E60/D60/F60：五请求原文回放；D61 再跑 cat14_60 通过。 |
| 61 | `36d3a61637b614b7c19b667b9be80eab6458b624` | 实现树；最终四请求原格式补充、回放及三端回执由 `62acb09ad4f8ddf55dc8a7e892b1294d62bbf698` 交付，使用最终版本判断。 |
| 62 | `679af3eeb6636ec4b36bf12661148c7694af0767` | E62/F62：真实 GORM 表列反射和 JDBC 点号名称替代；延后 simple_query 回归由 `65494876a213f6ebebd7465d67195bcbe633931b` 修复并通过，旧待回归已收尾。 |
| 63 | `157165bc643cad7fa935c9201b8b995d08aa3964` | E63/F63：真实键/索引反射及局部 DDL/默认值写入接线。 |
| 64 | `6bdbf6565d9b63073e90b48b41b164f06f3089bb` | E64/F64：复用 62/63 实现，仅增固定客户端测试/反射证据。 |

以上九个不同提交均实查 cat-file 为 commit，祖先检查退出 0。F58/F59/F60/F62/F63/F64 对来源提交无差异；F61 相对实现树的脚本及回执改动来自最终验收提交。最终验收提交到审查 HEAD 的整个 pkg/server 差异为空。七个 cat14 独立测试函数体与各自验收版本相同；早期来源之后共享生产代码仍有演进，历史通过不等于当前通过。

D61 前置六项完整 SHA 为 `0d874add21f06e8f341e64aaffedc0cc1310281c`、`26710cbe055c46823d3b82471cab9130a21076c4`、`e8b4497864ec152828a29811e418bf49d4405bc1`、`9eafd027447607280a113c85121984aae38eda06`、`9ea46bc0f88f7d95596e1430f5f561965ad123ac`、`36d3a61637b614b7c19b667b9be80eab6458b624`，分别承接夹具、序列 XID、函数持久定义、实际调用、PG 接线及目录投影。对象/祖先检查同样通过；不据此验收完整函数系统。

## DataGrip：来源与逐项结论

F58/requests.json 保留 DataGrip 2025.1.3 / DB-251.26094.87、macOS 26.1 (25B78) arm64、JBR 21.0.7+9-b895.130、pgJDBC 42.7.13/JDBC4.2；JAR SHA-256 为 `6e0e4cc2d8cae902084f8a2b18728b073a6fd9d1f87c9d8bff8f298c18185b93`。实采会话 272894638，时间 2026-11-08T14:40:38+08:00，54 条 IDE 日志关联 63 个 Parse，另 9 条仅在线端出现。当前 requests.json SHA-256 为 `db8a53aae38ea612daa9921ce0d1219860642a2ff06cded3d77162c8f27d833a`，与冻结提交逐字节相同。wire 摘要 `a8f1515fa4fd0566c03a227ee44b5bc7b5782c78d05ab530afb76b020343dec3` 来自历史元数据；原临时文件缺失，本轮未重算。

实际 namespace 参数为 int8/20、binary Bind 1、结果格式空列表（默认 text），不能改写成路线图人工探针的 oid26。25 个编号模板全文对应；两个具名模板有注释/格式差异，E58 已逐项记录。F60/F61 回执头保留来源身份和冻结散列，后续是 libpq 代发，不能称新 IDE 操作。

| 来源与适用 ID | 证据及实际判断 | 缺证主责/复验入口 |
| --- | --- | --- |
| 58：十组来源；DG-OWN、DG-PARAM/EMPTY、DG-OWN/ACL | 请求来源已实采；独立序列空边→真实拥有边→删除归零，Q/text/binary、NULL/最大 OID、越界22003、T→E/25P02/回滚I/SELECT 1、GRANT/REVOKE 42501 后目录仍可读，有历史通过证据。 | 初始DB/TABLE/INDEX/SEQ等拒绝仅诊断，后续交59–61；完整GUI交19。入口cat14_58/replay.py。 |
| 59：DG-DB/SCHEMA；DG-PARAM/EMPTY、DG-LIVE、DG-OWN/ACL | 原请求4/5/6/7/8/9/13/14/15/16/21/22/23/32核心链，数据库增删、注释/owner/ACL、namespace写XID提交前后更新/稳定OID、12组边界与恢复有历史证据；xid28/_xid1011修复原请求10类型缓存零行。 | 目前未证实身份辅助查询恢复，详见下节。41辅助项当时17成功/24缺口；60/61只覆盖指定请求，剩余按具体对象主责重采。cat14_59、F59/refresh.py。 |
| 60：DG-TABLE/COLUMN/INDEX/INDEX-COL/CONSTRAINT；DG-PARAM/EMPTY、DG-LIVE、DG-OWN/ACL | 原文37/48/49/50/51的逐列类型/来源/NULL、text/binary、真实xmin、复合列2,1、双namespace独立绑定、越界恢复、授权撤权、改列/删建新执行与旧挂起portal快照均有三端回执。每端140 prepared执行、19 portal消息。 | 协议刷新留证不代表UI逐步截图；表达式/未知事实、跨进程重启/RealTiKV未验。cat14_60/frozen_chain.py；UI交19。 |
| 61：DG-SEQ/VIEW/OWN、辅助函数源码60；DG-PARAM/EMPTY、DG-LIVE、DG-OWN/ACL | 35/58/60/61有Q、Describe、text/binary及原格式Bind、非空与NULL/最大OID空集、22003→E/25P02/回滚I恢复。序列7/3/1/100/5/true与真实XID；identity i边/列1；视图变更/删后空；SQL函数真实签名/源码和非owner调用8/9/10/NULL；权限与清理有回执。 | 视图反解只比固定两种等价形式，保留原字节；普通序列事务DDL/独立RESTART仍有门禁。cat14_61、definition_chain.py --case all；不验全函数/JDBC getFunctions，UI交19。 |
| 58–61：DG-UI | 来源冻结证明真实IDE发过请求，后续证明指定协议回放行为。 | 缺本组完整Explorer树、定义/依赖和两次DDL刷新截图与SQL/绑定关联；完整GUI未验收。路线图6181–6187的历史MockTiKV部分UI通过、RealTiKV最终列树待回归分开保留。主责19。 |

### 59 身份边界及后续覆盖

D61 的 `/tmp/cat14_61_ready.WKa6ae/cat14_59.log` 本轮仍可读：第42行 PQexec `select current_database(), current_schema(), current_user` 返回 ErrorResponse `0A000 malformed array literal`、Ready I；第74行为0 passed/1 failed，历史Cargo退出101。错误在首个会话身份辅助查询，不能据 Ready I 推导完整恢复或无副作用已验证。

早期 `/tmp/cat61-product.9j4vkh/sequence.log` 第19行 `SELECT current_user` 同错、第49行1 failed；`/tmp/astersql-task6-baseline-cat14_26.log` 第7行 `SELECT session_user,current_user` 原始帧同为0A000、第16行1 failed，均实查可读。这些佐证更早已有同类症状，不是完整旧基线重跑原cat14_59的证明，不强化回归归因。

最终验收提交至审查HEAD无pkg/server变更、未见后续行为通过收据，因此同时保留“59历史通过、61相邻检查失败、当前恢复缺证”。主责为独立会话身份/目录结果类型修复任务：核查current_user/session_user到标量编码路径，补相同身份SQL的红绿验证，按原资源规则复跑cat14_59及双参考。此项仅交缺口，不扩写生产修复。

## ORM：真实反射和 API 能力边界

E62–64已固定并实跑 GORM v1.25.12、postgres v1.5.9、pgx v5.5.5、Go 1.25.14。F62/go.mod.txt、go.sum.txt、各批 reflect.go.txt、workflow.py、reference.sh 是留存构建及调用入口。不能沿路线图早期“未选型”说明否定这些后续证据，也不能由反射推导模型CRUD通过。替代接口使用pgJDBC42.7.8、Java17.0.20.1+0，JAR摘要 `2a32a9dcbc42d67a50ad3a0de5efd102c8d2be46720045f2cbd6689f160ab7c7`，与DataGrip驱动分开。

| 来源、ID/字段组 | 实际结论与证据 | 缺口与复验入口 |
| --- | --- | --- |
| 62：O1/O3、O4表列；ORM-TABLE/COLUMN | 三端各7个实际GORM GetTables/ColumnTypes流程：空库描述、缺表42P01、owner/reader授撤权、id/a/b/note类型20/23/23/1043、note typmod34/draft、长度/可空性/注释、改列同连接刷新和T/E/I恢复。保留Parse未指定类型及独立Describe推断，CURRENT_DATABASE标签规范化单列。 | 固定GORM适配器会拆分Orm.Mixed，点号表和删建后字段改用实际JDBC getColumns，不能记为GORM点号支持。历史41帧三端一致，原临时帧现缺失。cat14_62/workflow.py/DottedColumns.java。 |
| 63：O2/O3/O4；ORM-KEY/INDEX | 三端各10个GORM场景、14个JDBC API：HasConstraint/HasIndex/GetIndexes及JDBC主外键完整字段。FK子列3,2→父键2,1、主键/普通索引区分、索引槽4,2；无权限HasConstraint=false无ErrorResponse。非root、点号/大小写、改名/默认变化、删建新OID、42P01/25P02/回滚及实际写回读留证。 | GetIndexes原SQL不保证键顺序；API所见a,note不能冒充目录4,2证明，后者靠独立探针。表达式/大schema性能未验。cat14_63/workflow.py/ReflectKeys.java。 |
| 64：O1/O2/O3/O4；ORM-DEFAULT/IDENTITY | 每端7次GORM ColumnTypes、10次JDBC getColumns。O1普通默认NULL/draft/生成表达式；O2 ALWAYS=a/BY DEFAULT=d、atthasdef=f、真实序列/i边和pg_get_serial_sequence。原生AUTO_INCREMENT反例为空identity，未知原生生成表达式0A000后SELECT 1恢复。O4改名/SET DEFAULT保持槽4/表序列OID/拥有边、写回读(1,ready)、删除后序列边消失/重建replacement默认NULL；GRANT/REVOKE42501及恢复。 | GORM AutoIncrement不暴露a/d和拥有边，完整语义由目录/JDBC补证。混合库原生owner缺口仍触发门禁，分库反例不能算混合库兼容。cat14_64/workflow.py/ReflectDefaults.java。 |

本轮重算匹配账本的快照SHA-256：F62/postgresql18.snapshot=`0500c2cdd8ffecca0035cc547c52b13886dc512329d1878626f147c2d1c4b5bb`；F63/gorm-postgresql18.json=`8615d9c82d38ce6b9c8b42d2811456e9d93d18b351cf94b00833be4171afa38b`、jdbc-fields.snapshot=`9d7178ceeae95bb2e54fdc411031d779e39f23d11a76a121ee465fbf2f33f053`；F64/postgresql18.snapshot=`764d6d38a1272bf824374772789cdc88eaf71e90b0eabaf00e468f2e87fc0f3c`。客户端二进制历史摘要见E62/63/64，本轮未重建或验证实际加载产物。

### 大计划19接续

[19-真实客户端完整流程](../../2026-10-24-postgresql18-后续整体实施/19-真实客户端完整流程.md)仍为未开始的粗粒度规划，需另拆窄任务。DataGrip接路线图第8章“DataGrip结构刷新/交接与窄实施切口”：真实服务数据源、自动请求、Explorer树、DDL后刷新、定义和清理逐项关联。ORM接“ORM模型流程/交接与窄实施切口”：冻结单一模型/配置及实际生成SQL，验证显式主键INSERT/真实回读、NULL/空串UPDATE、同连接ROLLBACK、重复主键23505/恢复及连接池清理。O1–O4反射、JDBC替代和管理连接写回读不能替代这些模型API行为。来源14能力和19产品验收分别判断。

## 历史运行收据与本轮检查分账

产品历史端点为真实Domain/ConcreteSessionDriver/PG TCP listener及真实非root。F60/F61明确为canonical内存KV，不是RealTiKV。参考端为私有Unix socket/UTF8独立集群，18.4/18.6实际180004/180006；postgres摘要分别 `9e120e78126eff196e43ac2c9485b7f0162c07d7902d04ee7add95bf073e10f4`、`b1bb5425225d13f1b9265112da8662b2822fe643aee03fa415c1a37db8aabb2f`。完整version/pg_config/编译器信息见D59/D60/D61与F60/F61的参考元数据。OID/XID仅比较同端关联。

| 来源 | 沿用的运行规模/退出码 | 精确命令、清理及原始材料位置 |
| --- | --- | --- |
| 58 | Ready三精确项各1通过/0；两参考各104请求，另各1聚焦流程/0。 | E58“实跑与Ready证据”的cat14_58/cat14_45/cat14_52、focusref-final.sh等完整命令；/tmp/cat14_58_live.dS6ymO现不存在，冻结仍在。诊断拒绝不算通过。 |
| 59 | Ready六精确项各1通过/0，两参考各1场景/0；额外旧测试各1失败/101。后续cat14_59为1失败/101。 | E59/D59任务8完整Cargo/参考/版本命令；旧模板/授权漂移与后续身份失败分别保留，不合并归因。 |
| 60 | Ready cat14_60及cat60_reloptions各1通过/0；每端140 prepared/19 portal；D61相邻cat14_60再1通过/0。 | D60任务8 Ready的CAT60_OUTPUT、两参考frozen_chain.py等完整命令；三端frozen-*.jsonl留存，事件376/380/380。 |
| 61 | 产品cat14_61为1通过/0；两参考各3场景/0。prepared按35/58/60/61为产品90/38/53/22、参考各86/38/53/22，另每端4次原格式Bind。 | D61 Ready完整cargo test -j 1及definition_chain.py --case all；三端590/585/585事件回执，不把事件数算测试数。 |
| 62 | Ready54有效Rust项/0；延后4精确项各1通过/0，原simple_query失败/101已修复；每端7个GORM流程。 | E62“验证”“延后回归收尾”的完整Cargo/cmp/参考命令；/private/tmp/cat14-62.yaogTi5G现缺失，仅账本和仓库快照留存，不称本轮逐帧重比。 |
| 63 | Ready36有效Rust项/0；两参考各1工作流/0；每端10GORM场景/14JDBC调用/223记录。 | E63完整收据命令；/private/tmp/cat14-63.XSSlleUx现缺失，快照/源码可查，未重建客户端。 |
| 64 | Ready八精确项各1通过/0，两参考各1工作流/0；JDBC原始28行、16协议字段/API24字段。 | E64完整命令；/private/tmp/cat14-64.orerS6现缺失，两次历史夹具门禁失败不改记为生产修复。 |

各来源均记录动态槽位1、绝对 `CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`，60/61还记录同值CARGO_BUILD_BUILD_DIR。原收据记录关闭连接/statement/服务、删除对象/角色/临时集群并释放自有锁、保留缓存。本轮不重跑、不跨轮累加：模板/libpq回放、实际反射、UI产品流程分别计数。

## 精确静态命令、退出码与风险

从仓库根目录执行以下命令。原标题匹配退出0，实际覆盖全部七源任务；59/60/61虽用“## 59 ·”形式，仍被原表达式匹配。另用补查退出0核对这三项，不存在标题缺证。

```sh
git rev-parse HEAD
rg -n '^## (任务[[:blank:]]*|批次[[:blank:]]+)?(58|59|60|61|62|63|64)([^0-9]|$)' '.plans/2026-10-29-postgresql18-目录权限可见性与内省链/接口与证据.md'
rg -n '^## (59|60|61)[[:blank:]]' '.plans/2026-10-29-postgresql18-目录权限可见性与内省链/接口与证据.md'
git diff --name-only 62acb09ad4f8ddf55dc8a7e892b1294d62bbf698 c2e966d866d9418258f8be49e502ef4787dd24eb -- pkg/server
shasum -a 256 pkg/server/testdata/cat14_58/requests.json pkg/server/testdata/cat14_62/postgresql18.snapshot pkg/server/testdata/cat14_63/gorm-postgresql18.json pkg/server/testdata/cat14_63/jdbc-fields.snapshot pkg/server/testdata/cat14_64/postgresql18.snapshot
git diff --check
git diff --no-index --check /dev/null '.plans/2026-10-29-postgresql18-目录权限可见性与内省链/验收分项/74-DataGrip与ORM内省验收核对.md'
git diff --cached --check
```

除no-index新增比较允许退出1（存在新增内容）外，上述命令退出0、无空白诊断。以下静态Python块核验全部完整SHA、七个测试体与夹具、收据头/尾和本报告链接，退出0；解析回执不算运行行为测试。

<!-- static-audit-start -->
```python
from pathlib import Path
import hashlib, json, re, subprocess
report = Path('.plans/2026-10-29-postgresql18-目录权限可见性与内省链/验收分项/74-DataGrip与ORM内省验收核对.md')
head = 'c2e966d866d9418258f8be49e502ef4787dd24eb'
text = report.read_text()
for sha in sorted(set(re.findall(r'`([0-9a-f]{40})`', text))):
    assert subprocess.check_output(['git', 'cat-file', '-t', sha], text=True).strip() == 'commit'
    subprocess.run(['git', 'merge-base', '--is-ancestor', sha, head], check=True)
versions = [(58,'23343e1945f285488720892c82f7f4449cdc6b73'), (59,'ced54074d228dc9371924f2dc17f00185dc4d3fb'), (60,'750e5723d90fee6e81594155626fe4939f149624'), (61,'62acb09ad4f8ddf55dc8a7e892b1294d62bbf698'), (62,'679af3eeb6636ec4b36bf12661148c7694af0767'), (63,'157165bc643cad7fa935c9201b8b995d08aa3964'), (64,'6bdbf6565d9b63073e90b48b41b164f06f3089bb')]
for n, sha in versions:
    subprocess.run(['git', 'diff', '--exit-code', sha, head, '--', f'pkg/server/testdata/cat14_{n}'], check=True)
    file = 'pkg/server/' + ('pg_datagrip_test.rs' if n in (59,60,61) else 'pg_client_integration_test.rs')
    texts = [subprocess.check_output(['git', 'show', rev+':'+file], text=True) for rev in (sha,head)]
    bodies = [re.search(r'^fn cat14_'+str(n)+r'\(\).*?^}', t, re.M|re.S).group() for t in texts]
    assert bodies[0] == bodies[1], n
for n, names, counts in [(60,['frozen-aster.jsonl','frozen-reference-18.4.jsonl','frozen-reference-18.6.jsonl'],[376,380,380]), (61,['aster.jsonl','reference-18.4.jsonl','reference-18.6.jsonl'],[590,585,585])]:
    for name, count in zip(names, counts):
        file = Path(f'pkg/server/testdata/cat14_{n}')/name
        rows = [json.loads(line) for line in file.read_text().splitlines()]
        assert len(rows) == count and rows[-1]['exit_code'] == 0
        assert rows[0]['frozen_sha256'] == 'db8a53aae38ea612daa9921ce0d1219860642a2ff06cded3d77162c8f27d833a'
        print(file, len(rows), hashlib.sha256(file.read_bytes()).hexdigest())
for target in re.findall(r'\]\(([^)]+)\)', text):
    assert (report.parent/target.split('#')[0]).exists(), target
print('task74 static audit passed; behavior runs=0')
```
<!-- static-audit-end -->

执行该Python块的精确入口：

```sh
python3 - <<'PY'
from pathlib import Path
p = Path('.plans/2026-10-29-postgresql18-目录权限可见性与内省链/验收分项/74-DataGrip与ORM内省验收核对.md')
s = p.read_text().split('<!-- static-audit-start -->')[1].split('<!-- static-audit-end -->')[0]
exec(s.split('```python\n')[1].rsplit('```', 1)[0])
PY
```

正确性风险：身份查询已知失败、视图限定归一化及GORM API字段不足；已分层保留证据。兼容性风险：固定build/驱动不同、临时原始日志缺失、辅助目录缺口和原生混合库门禁，不能由拒绝/零行或文档完成推导兼容。性能：本轮无生产变更，无大目录/并发/连接池测量。未验证当前行为、完整GUI、ORM模型流程、RealTiKV、全量回归、持久重启及其他工作流H1–H3；未运行Cargo/Go/lint/数据库/客户端。任务66消费本报告，独立修复身份边界后由19续做产品验收。
