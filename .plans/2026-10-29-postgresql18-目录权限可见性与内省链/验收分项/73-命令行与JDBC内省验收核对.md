# 73：命令行与 JDBC 内省验收核对

审查 HEAD：`f49da8b420b96e1f132fff2aa49a4911a34b95b2`。审查日期：2026-11-27。状态：静态审查已完成，供任务 66 汇总；不表示在此 HEAD 重新运行客户端通过。

## 契约与证据口径

范围为来源任务 50–57，对照 [路线图](../../../docs/postgresql-18-core-compatibility-roadmap.md) 第 6 章「命令行客户端内省流程」「驱动元数据内省流程」（验收表行 5226–5230、5270–5277）。[接口与证据](../接口与证据.md) 的任务标题为稳定定位入口；本次行号依次为 23285、24056、24286、24418、24493、24573、24612、24633。L/R/C/P 分别是数据库、关系、列和按 OID 参数查询，不是新验收 ID。

公共证据起点 `62acb09ad4f8ddf55dc8a7e892b1294d62bbf698`、历史静态基线 `de8e3180cfe4dae852b5d9d074eb2d0ca3c16bd3` 均为 commit，且为审查 HEAD 的祖先。八个源条目内共 32 个不同的完整提交 SHA 均经对象类型和祖先检查，全部通过。此处只审查本端已有历史证据，不访问在线手册，也不把路线图早期“待运行”描述当作后续实现失败。

本轮 Rust/Go/数据库/客户端实际运行数均为 **0**。以下“历史通过”均沿用账本收据。八个 testdata 目录从各自实施提交到审查 HEAD 均无差异；7 个 Rust 客户端测试函数正文未变，任务 55 唯一变化是移除旧主键名改写，见后续替代。测试仍由 `pkg/server/lib.rs:192–193` 的独立模块注册，`pkg/server/doc.go` 不存在，已读取根及 `pkg/server/AGENTS.md`。RustCodeGraph status 可用，并通过定点 node 核对测试工厂、快照比较、清理及 JDBC 字段定义。

## 固定环境与协议边界

历史本端由 CreateAnalyzeSession → ConcreteSessionDriver → Server/PgService/CatalogQuery，使用真实 TCP 入口及 BootstrapRootAndNativeAccounts；管理员只建立账号和授权，业务由真实非 root owner/reader 执行，不能与旧 InsecureRootOnly 总流程混为一谈。底层为既有 unistore/mock KV 工厂，不能推出 RealTiKV 验收。

libpq 固定 18.6，PQlibVersion=180006，库 SHA256 `b751786f00519a189173e86ad480745d77fe2029b21c81af5a250f88910a36f0`；psql 固定 18.6，二进制 SHA256 `c9aab82505bbacadd5633ec1490823a5f2bd8dffeb158bad4646a89228f6db70`。参考服务分别为 PostgreSQL 18.4 Homebrew 和 PostgreSQL 18.6，postgres SHA256 分别为 `9e120e78126eff196e43ac2c9485b7f0162c07d7902d04ee7add95bf073e10f4`、`b1bb5425225d13f1b9265112da8662b2822fe643aee03fa415c1a37db8aabb2f`；完整构建选项见账本任务 50、51、52。不能将参考服务版本与客户端库版本互换，本端自报 18.0 compatibility 也不是参考端版本。

JDBC 固定官方 pgJDBC 42.7.8，JAR SHA256 `2a32a9dcbc42d67a50ad3a0de5efd102c8d2be46720045f2cbd6689f160ab7c7`。53–56 历史 Java 为 17.0.20.1+0；57 为 21.0.7+9-b895.130，不能统一填成 Java 17。prepareThreshold=1，hideUnprivilegedObjects 两值分连接核对。实际方法生成请求及 TypeInfoCache 补充请求有历史收据，非手写 SQL 冒充驱动。53 基线为文本；54–56 prepared 复用有实际 binary 列，57 类型缓存为文本。启动/认证载荷不在 53 的 wire 采样中，不能把目录收据推广到完整认证链或第 8 章 CRUD/格式切换验收。

## 源任务逐项结论

下列路径均相对仓库根；对应 Rust 函数统一位于 `pkg/server/pg_client_integration_test.rs`，复验过滤器为 `pg_client_integration_test::cat14_<编号>`。

| 来源、完整实施 SHA | 适用验收 ID | 实际结论、证据位置与边界 |
| --- | --- | --- |
| 50 `c843f40ee9f7cc31362c4087023fb399e42b0d22` | CLI-LIBPQ-LIVE、CLI-LIBPQ-PREPARED；CLI-EMPTY/PRIVILEGE、CLI-RECOVERY 的 libpq 部分 | 历史通过。`testdata/cat14_50/libpq.py`（下同均在 `pkg/server/`）；账本任务 50 内保留 SQL S1–S29、描述 F0–F8、三端逐调用原文及实际 PQtrace。空库→CREATE→DROP→重建的 L/R/C 与同端动态 OID、U2≠U，R/C prepare 的 OID[]、P 的 [26]、文本/网络序、NULL/0/最大 OID/旧 OID、PQ 七项字段与逐值均有断言。真实 GRANT/REVOKE 为 42501→读两行→42501，NULL 与空串分开；缺目录 42P01 后恢复；事务内非法 OID 22P02/E→25P02→ROLLBACK/I。MySQL 同 Server 持续连接前后读值 50、PING/QUIT。不替代 psql。 |
| 51 `c3e4e414345007eee9069aa6831792774274ef28` | CLI-PSQL-LIVE、CLI-RECOVERY；CLI-EMPTY/PRIVILEGE 的 owner/CREATE 部分 | 历史通过。`testdata/cat14_51/{psql.py,psql18_6.json}`；现场固定 psql -E 生成 Q1–Q13，三端各 11 次元命令/38 次 libpq 回放，后者只替换同端 OID 字面量。库 owner/UTF8/C、表 id/label、改型 varchar(11)、删除重建 note、五个函数签名逐字段核对。空表列表退出 0、空表描述退出 1，严格脚本 15 查询在无匹配处退出 3；不是把非零退出一律当失败。撤 CREATE 得 42501/I，恢复后 DDL 成功；非法正则 2201B，缺目录扩展流 E 后 ROLLBACK/I。 |
| 52 `d6701f9b4e0d2f2afff293cf0f426e18bef2c8f9` | CLI-EMPTY/PRIVILEGE、CLI-RECOVERY，复核 CLI-LIBPQ-LIVE/CLI-PSQL-LIVE | 历史通过。`testdata/cat14_52/{privilege.py,psql18_6.json}`；每端 22 元命令、85 目录回放，owner/reader/none 独立 LOGIN。无 CONNECT 在启动 42501、psql 退出 2；GRANT 后可连、REVOKE 后新连接再拒。无 USAGE 的未限定列表隐藏表，显式描述仍返回事实；无 SELECT 的目录不被抹掉，读表 42501、严格脚本退出 3，libpq 原连接/psql 新连接 SELECT 1 恢复。空用户库仍含系统 schema，R/C 零行保留描述，授权后 (52,NULL)/(53,'')；42P01/I 与事务扩展 E→ROLLBACK/I 分开记录。 |
| 53 `5b8889019a782df5e5f5b9066363262146db3f34` | JDBC-SCHEMAS/TABLES、JDBC-PARAMETERS、JDBC-LIVE/CASE/PRIVILEGE、JDBC-REJECTION/RECOVERY | 历史通过，解析测试漂移另见下节。`testdata/cat14_53/{JdbcCatalog.java,postgresql18.snapshot}`；三端各 90 调用/探针。两列 schemas、十列 tables，服务器 name19 与合成字段、REMARKS NULL/注释、末五列空串逐项保存；null/空 catalog/异库、%/_/转义、types null/空数组/TABLE/VIEW、Jdbc.Dot。hide 开关及 CONNECT/USAGE/SELECT、pg_am PUBLIC SELECT 撤授有真实会话证据。Parse 1043/Bind 文本，补充字段 Parse/Bind 各端 22 条；Ready I=196,T=2,E=2。非法 LIKE 22025→25P02→ROLLBACK→SELECT 1。 |
| 54 `eec2414159c987c1b5a6b9e22047e905fbfbafc3` | JDBC-COLUMNS、JDBC-PARAMETERS、JDBC-LIVE/CASE/PRIVILEGE、JDBC-REJECTION/RECOVERY | 历史通过，旧 owner 测试已修正。`testdata/cat14_54/{JdbcColumns.java,postgresql18.snapshot}`；29 正常调用、141 完整记录。24 合成字段、16 服务器字段，label varchar 长度/默认/注释、numeric(9,2)、identity/generated、数组、删列序号 5→4 与跨表 row_number 重置；点号表 simple/extended 都走真实 getColumns。附加 TypeInfoCache 按各端 domain OID/int4 参数查 cardinal_number，第二次复用缓存。Parse [1043] / [1043,1043] / [1043,1043,1043]，prepared 后整数列 binary。42501 授撤权、22025/T→E/25P02、42P01 后同连接再次反射与恢复有收据。 |
| 55 `9eeb42ee5074e45fd4b51f5135da7008e5b21211` | JDBC-PK/FK、JDBC-PARAMETERS、JDBC-LIVE/CASE/PRIVILEGE、JDBC-REJECTION/RECOVERY | 历史通过，隐式 PK 名差异已后续替代。`testdata/cat14_55/{JdbcKeys.java,postgresql18.snapshot}`；每端 42 调用，六 PK/十四 FK 字段逐值与 wasNull。复合 b,a 顺序，FK b→b/a→a，规则 0/2/7；引用/点号/大小写另一组 1/0/7。NULL/空串/异库、空库/无键、hide 开关、ALTER/DROP/重建、非 owner、42P01→25P02→ROLLBACK→恢复及关闭有证据。Parse [1043,1043]，复用时 KEY_SEQ/规则 binary。max_index_keys 本端 16、参考 32 是能力边界；参考 INCLUDE 不扩大本端 DDL。 |
| 56 `787898569dd0f882ac97afb54221ebebe65d0ad2` | JDBC-INDEX、JDBC-PARAMETERS、JDBC-LIVE/CASE/PRIVILEGE、JDBC-REJECTION/RECOVERY；IDX-OPTIONS/IDX-SHAPE 拒绝边界 | 历史通过并有明确差异。`testdata/cat14_56/JdbcIndexes.java`、`pg_catalog_test.rs::cat14_56_index_facts`。每端 30 调用，本端 62 DataRow、参考各 64（参考接受 DESC/部分索引）；十四字段、unique/approximate 四组合、普通/复合索引、改名/删建、精确 %/_/点号表名及权限恢复。CARDINALITY float4/700 为未分析 NULL、真实 ANALYZE 后 2，重建失效、新空索引分析后 0；PAGES int4/23 始终 NULL，保留 wasNull，按契约跳过物理页数比较。Parse 两个或一个1043，复用列7/8/11/12 binary；DESC/部分索引发布前0A000且后续反射无残留，参考分别有 D/谓词。 |
| 57 `a6b9a754835fbd970e0f06bd22922302a44ee5c6` | JDBC-TYPES、JDBC-PARAMETERS、JDBC-LIVE/CASE/PRIVILEGE、JDBC-REJECTION/RECOVERY | 有界类型集历史通过，不是 PG 全类型等价。`testdata/cat14_57/TypeProbe.java`、`pg_catalog_test.rs::jdbc_type_input_wire`；三端各12调用，主查询/缓存请求原样，Parse/Bind []、text。18合成字段逐项，int4→4、varchar→12、serial 驱动合成且无新OID，四类未用字段真NULL。服务器 typname19/oid26；typinput regproc24、array_in 的750二进制000002ee独立验证。USAGE过滤为66→63→66，不过滤70；参考411→408→411，建表数组增加到412，本端70不增加。USING缺列42703、缺函数42883、42P01/E→25P02→ROLLBACK/I与恢复有历史证据。 |

## 后续替代与现行证据边界

任务 53 的解析阶段旧期望由 `69689cc5c0e9402954f66effd4ba62a0d7f1f913` 修正，账本「延后回归结案」记载 13 解析项及 5 精确项全部通过。任务 54 的旧 owner 拒绝断言由 `64965bc0ec10a35c4390429b15a673ab98431c31` 修正，保留完整 RetrieveDataTypes 模板、name19/root owner、排序与空用户命名空间；收尾两项通过。不能把这两处已收尾失败继续报作当前阻塞。

任务 55 的 PRIMARY 例外由 `157165bc643cad7fa935c9201b8b995d08aa3964` 删除。仅追踪其对本任务的隐式 PK 持久名字和原测试比较影响；账本任务 63 明载 cat14_55 按未修改冻结值复跑通过，不吞并 ORM 全流程。当前函数直接比较 jdbc_probe_pkey，原快照未改；旧 PRIMARY 差异应标“历史存在、后续已替代”，不能宣称当前仍容忍该例外。旧无 PG 名字的历史对象仍受来源策略约束。

任务 57 的 regproc 内部编号冲突由 `65494876a213f6ebebd7465d67195bcbe633931b` 修正，外部 OID24 不变；账本任务 62「延后回归收尾」四项精确测试含 cat14_57，通过数4，不能将这次复验冒称全八流程重跑。以上后续 SHA 均为已进入审查 HEAD 的 commit。

最新源提交（56）之后共享目录、表达式、结果编码仍有后续变更，例如 `68e594add2f6458559337c7cac3d949fc10d088d`（索引注册事实）、`fc98576ae05a8203ec082aec70836381ac7fd53d`（表列约束描述/varchar数组）、`750e5723d90fee6e81594155626fe4939f149624`（表列描述）。本报告不根据夹具未变推导当前运行必过；当前 HEAD 的八个精确客户端过滤器仍需在获准的行为回归批次运行。此任务不扩大实现、不运行这些命令。

## 收据可用性、历史计数与复验责任

| 来源 | 沿用历史运行数（非本轮） | 现存证据与缺证主责/复验入口 |
| --- | --- | --- |
| 50 | Ready 3项各1通过；PG18.4/18.6各1完整流程；本端账本86次libpq调用 | 账本内嵌原始SQL/字段/三端逐调用与版本/脚本，仓库libpq.py可定位。原临时stage文件不是持久复现前提；CLI负责人按cat14_50及libpq.py重建。 |
| 51 | Ready11项；每参考端1流程、11元命令/38回放 | 已提交psql18_6.json及账本；冻结回放不是独立真实psql采样的替代，后续CLI负责人复跑cat14_51并保留-E原文。 |
| 52 | Ready4项；每参考端1流程、22元命令/85回放 | 已提交快照及内嵌构建/测试收据；CLI权限负责人复跑cat14_52，重核新连接启动拒绝与原连接恢复。 |
| 53 | 初轮9精确项通过；收尾18项通过，均含重跑，不累加去重；参考各90调用 | `/tmp/cat14_53.EkICWp` 已不存在。快照可审计；完整wire/startup边界只能沿用账本。JDBC负责人重跑cat14_53，恢复final-aster-wire.jsonl及两版参考wire，补持久归档。 |
| 54 | Ready17项；收尾2项；参考各29调用/141记录，不累加去重 | `/tmp/cat14_54.M4davZ` 已不存在；同目录snapshot仍在。JDBC列负责人复跑cat14_54、旧columns测试，重新保存16列wire及类型缓存请求。 |
| 55 | Ready25项；每端42调用；63后续另有cat14_55单项通过 | `/tmp/cat14_55.UB918i` 及替代收据 `/private/tmp/cat14-63.XSSlleUx` 的可用性须分别确认（后者本轮未检查）。冻结快照仍在；JDBC键负责人重跑cat14_55，保留现行无PRIMARY改写比较及补充请求。 |
| 56 | Ready4项；每参考端1流程、各30调用 | `/tmp/cat14_56.c6BCcG` 已不存在。Java断言仍在，无独立已提交全量wire快照。JDBC索引负责人复跑cat14_56及cat14_56_index_facts，重采NULL/0/非零估计与拒绝后无残留。 |
| 57 | Ready8精确项；两参考各12调用；62后续4项中含57 | `/tmp/cat14_57.QJHip7` 已不存在。TypeProbe.java仍在，无独立已提交全量wire。JDBC类型负责人复跑cat14_57及jdbc_type_input_wire，重采两版参考和全部类型集差异。 |

历史 Cargo 收据均登记槽位1、`CARGO_TARGET_DIR=/Users/Shared/work/dir/data/codes/astersql-tidb/target/rust-slot-1`、阶段结束释放锁保留缓存；各条目的精确命令、环境变量与退出码见账本对应「验证/验证收据/延后回归」小节。单项复验模板是 `cargo test -p astersql-server --lib pg_client_integration_test::cat14_<编号> -- --exact --nocapture --test-threads=1`，须按当前资源规则领取槽位，配置对应固定psql/libpq/JAR/Java并重新保留版本、端点、原始wire和清理。此模板是复验入口，未在本轮执行。

清理证据限于历史流程及当前测试意图：50 RAII退出及双listener；51–57 关闭客户端/服务、删自有库/角色并核监听器不可连。临时参考集群在历史脚本退出时清理。没有当前服务资源或生产对象清理观测，不把临时日志消失当成当年清理正确性的独立证明。

## 本轮静态命令、退出码与风险

采用 Ready 文档范围；`.agents/skills/tidb-verify-profile/SKILL.md` 不存在（读取退出1），按公共规则及根AGENTS选择文档检查。仅新增本报告，未改生产、测试、共享账本、路线图或plan.md，不触发Bazel准备、failpoint、cargo fmt或make lint。

仓库根执行下列命令，除特别说明均退出0：

```bash
git rev-parse HEAD
rg -n '^## (任务[[:blank:]]*|批次[[:blank:]]+)?(50|51|52|53|54|55|56|57)([^0-9]|$)' '.plans/2026-10-29-postgresql18-目录权限可见性与内省链/接口与证据.md'
/Users/xiangmin/.rustcodegraph/bin/rustcodegraph status
/Users/xiangmin/.rustcodegraph/bin/rustcodegraph explore 'pg_client_integration_test cat14_50 cat14_51 cat14_52 cat14_53 cat14_54 cat14_55 cat14_56 cat14_57'
/Users/xiangmin/.rustcodegraph/bin/rustcodegraph node --file pkg/server/pg_client_integration_test.rs --offset 60 --limit 307
/Users/xiangmin/.rustcodegraph/bin/rustcodegraph node cat14_52
/Users/xiangmin/.rustcodegraph/bin/rustcodegraph node cat14_54
/Users/xiangmin/.rustcodegraph/bin/rustcodegraph node cat14_55
/Users/xiangmin/.rustcodegraph/bin/rustcodegraph node cat14_56
/Users/xiangmin/.rustcodegraph/bin/rustcodegraph node cat14_57
/Users/xiangmin/.rustcodegraph/bin/rustcodegraph node --file pkg/server/testdata/cat14_56/JdbcIndexes.java --offset 1 --limit 90
/Users/xiangmin/.rustcodegraph/bin/rustcodegraph node --file pkg/server/testdata/cat14_57/TypeProbe.java --offset 1 --limit 80
git log --format='%H %s' -S 'The implicit child PK uses the native persisted index' -- pkg/server/pg_client_integration_test.rs
git show 157165bc643cad7fa935c9201b8b995d08aa3964 -- pkg/server/pg_client_integration_test.rs
git diff --check
git diff --no-index --check /dev/null '.plans/2026-10-29-postgresql18-目录权限可见性与内省链/验收分项/73-命令行与JDBC内省验收核对.md'
```

标题检查命中全部8项。`git diff --check` 退出0，no-index检查退出1且无新增空白诊断（新增内容比较），提交前另运行 `git diff --cached --check`。初次误用 `.plans/docs/postgresql-18-core-compatibility-roadmap.md` 查找报路径不存在，已改用仓库 `docs/postgresql-18-core-compatibility-roadmap.md`；不是来源缺失。

另以Python3调用subprocess逐项执行 `git cat-file -t <SHA>` 和 `git merge-base --is-ancestor <SHA> f49da8b420b96e1f132fff2aa49a4911a34b95b2`（32个去重来源SHA、2个公共基线及2个额外替代提交均退出0），并执行八条 `git diff --exit-code <本表实施SHA> f49da8b420b96e1f132fff2aa49a4911a34b95b2 -- pkg/server/testdata/cat14_<编号>`（均0）。Python对git show的八个函数全文比对，除55的已说明删除段外均一致；对快照用hashlib.sha256核对52/53/54与账本散列一致。目录exists检查53–57均False，脚本退出0，不等于原始日志存在。以上均只读静态检查。

以下为最终重复核验的完整静态命令，退出0；包含上述SHA、夹具、快照、缺证目录及来源/验收ID检查：

```bash
python3 - <<'PY'
import hashlib, pathlib, re, subprocess
base = pathlib.Path('.plans/2026-10-29-postgresql18-目录权限可见性与内省链')
ledger = (base / '接口与证据.md').read_text()
report = (base / '验收分项/73-命令行与JDBC内省验收核对.md').read_text()
head = 'f49da8b420b96e1f132fff2aa49a4911a34b95b2'
extra = ['62acb09ad4f8ddf55dc8a7e892b1294d62bbf698',
         'de8e3180cfe4dae852b5d9d074eb2d0ca3c16bd3',
         '157165bc643cad7fa935c9201b8b995d08aa3964',
         '65494876a213f6ebebd7465d67195bcbe633931b']
shas = set(extra)
def git(*args):
    return subprocess.check_output(['git', *args], text=True)
for n in range(50, 58):
    section = re.search(r'^## 任务 '+str(n)+r'\b.*?(?=^## |\Z)', ledger, re.M|re.S).group()
    hashes = re.findall(r'(?<![0-9a-f])[0-9a-f]{40}(?![0-9a-f])', section)
    shas.update(hashes)
    # 57先列授权基线，再列实施提交；其余首项即实施提交。
    implementation = hashes[1] if n == 57 else hashes[0]
    path = f'pkg/server/testdata/cat14_{n}'
    subprocess.run(['git', 'diff', '--exit-code', implementation, head, '--', path], check=True)
    def body(rev):
        source = git('show', rev+':pkg/server/pg_client_integration_test.rs')
        return re.search(r'^fn cat14_'+str(n)+r'\(\).*?^}', source, re.M|re.S).group()
    if n == 55:
        assert body(implementation) != body(head)
        assert 'native persisted index' not in body(head)
    else:
        assert body(implementation) == body(head)
    assert f'| {n} ' in report
for sha in sorted(shas):
    assert git('cat-file', '-t', sha).strip() == 'commit'
    subprocess.run(['git', 'merge-base', '--is-ancestor', sha, head], check=True)
for n, expected in [(52, 'ef7d8444cf4bfc5386b85bb0e2817e218c17f0a9ae3c496805979b7b4b7ebf96'),
                    (53, 'e9301e296b581b584719b0a81e96c7e082ea658ce643dc5b5e41964ed4aa6d4d'),
                    (54, '1e2ed2fd7fb2360a57966c95684186a88b7b4a171a7d3556e10785fec5445827')]:
    name = 'psql18_6.json' if n == 52 else 'postgresql18.snapshot'
    assert hashlib.sha256(pathlib.Path(f'pkg/server/testdata/cat14_{n}/{name}').read_bytes()).hexdigest() == expected
for directory in ['/tmp/cat14_53.EkICWp', '/tmp/cat14_54.M4davZ', '/tmp/cat14_55.UB918i',
                  '/tmp/cat14_56.c6BCcG', '/tmp/cat14_57.QJHip7']:
    assert not pathlib.Path(directory).exists()
for acceptance in ['CLI-LIBPQ-LIVE','CLI-LIBPQ-PREPARED','CLI-PSQL-LIVE','CLI-EMPTY/PRIVILEGE',
                   'CLI-RECOVERY','JDBC-SCHEMAS/TABLES','JDBC-COLUMNS','JDBC-PK/FK','JDBC-INDEX',
                   'JDBC-TYPES','JDBC-PARAMETERS','JDBC-LIVE/CASE/PRIVILEGE','JDBC-REJECTION/RECOVERY']:
    assert acceptance in report
print('PASS', len(shas), 'commits; 8 source tasks; 13 acceptance IDs; 3 snapshot hashes; 5 absent receipt directories')
PY
```

交付时共享HEAD已推进至 `6690e3ab97604603c5281904cded30b1da9692a6`（其他分项提交）；本报告仍固定开头审查HEAD，避免将并行文档提交误作行为复验。未纳入他人工作区改动。

正确性风险是历史收据无法证明当前HEAD行为，部分完整wire原文已随临时目录丢失；兼容性风险是固定版本/类型子集、PAGES NULL、DESC/部分索引拒绝以及旧对象命名边界。性能未作基准或大目录压力验证。未验证当前客户端执行、真实TiKV、全workspace、其他客户端/驱动版本、完整协议3.0/3.2矩阵、UI或ORM产品验收，也未运行H1–H3探针。任务66应分别汇总“历史通过且有持久快照”“仅账本收据”“明确兼容边界”“当前待复验”，不把本静态报告折算成新增通过测试数。
