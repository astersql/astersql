# `pkg/session/runtime/pg_schema.rs`

数据库内PostgreSQL namespace的持久身份、owner、USAGE/CREATE事实、search_path绑定与原生关系名桥接。Namespace记录保存在现有共享KV，临时关系身份只归当前连接；不为PG namespace另建原生数据库。

## 数据库授权消费者

CREATE SCHEMA在写入namespace前调用`pg_require_database_privilege(4)`，与共享数据库CREATE查询一致；非root CREATE SCHEMA AUTHORIZATION其他角色仍保留现有局部门禁。`pg_allocate_temporary_identity`在每次临时关系分配前调用`pg_require_database_privilege(2)`，撤销TEMPORARY会拒绝新的临时对象，不删除已有临时表。

`pg_bind_relation`先处理当前连接未限定schema的本地临时表，保持其遮蔽永久关系和撤权后的已有表可用；永久对象仍按有效search_path与namespace USAGE/CREATE事实绑定。ACL事实未知不会转换成无权限false，bootstrap管理路径保留历史兼容边界。

聚焦回归：`pg_catalog_test::cat14_17`；namespace owner/绑定既有回归分别由cat14_13、cat14_14及pg_schema_test维护。类型/函数owner类别不属于数据库ACL事实扩展。


## 类型owner（目录任务15）

PgStandardSchema复用同一KV记录保存逐类型bootstrap owner及按数据库ID的显式owner覆盖。标准域内部ID与内置类型OID分别存储，避免编号碰撞。server传入已有COLUMN_TYPES声明；新记录初始化在同一事务登记真实bootstrap稳定角色OID，旧记录只登记稳定声明，不补缺失owner。查询只合并当前数据库覆盖，不更改标准视图owner。

管理员ALTER TYPE/DOMAIN OWNER仅处理已注册类型，类型身份不变；内置基础类型的数组owner同事务同步，直接修改数组或用DOMAIN修改非域为42809。共享角色不存在42704，非管理员42501，事务内由现有server DDL门禁拒绝。目录仅在读取缺源typowner时0A000，标识/name继续可读，外连接未匹配为SQL NULL。独立pg_schema_test::cat14_15_historical_type_owner_is_not_backfilled及server cat14_15覆盖真实KV升级/显式迁移和reader协议行为；不开放CREATE TYPE/DOMAIN。

## 命名空间授权（目录任务18）

Namespace的同一PgNamespaces记录新增可空grants，保存稳定grantor/grantee OID、USAGE(1)/CREATE(4)及grant options。新建schema同事务保存真实owner默认ACL；历史缺grants或owner不能从名字集合回造历史授权，nspacl/has_schema_privilege拒绝0A000。PgNamespaceFact.privilege_fact复用共享PgDatabaseFact的ACL校验/继承判断，文本codec按UC顺序；search_path及关系绑定对完整ACL沿同一有效权限判断，旧内置namespace保留原生执行兼容边界但不伪造可展示ACL。Privileges规范化旧Usage/RevokeAll API，经同一KV原子更新、真实grantor选择、RESTRICT/CASCADE；owner变更合并重写ACL身份，rename保留记录、drop移除记录、角色删除检查悬空引用。独立cat14_18_namespace_acl_provenance_atomicity_and_lifecycle覆盖缺源/损坏、失败不提交和重建身份。

管理员namespace事实与授权只读取既有稳定角色名字映射，不因无关旧原生账户尚无完整PG声明而中断。内部身份载体的属性保持unknown，不作为pg_roles展示默认值；非管理员授权和函数查询仍使用真实完整角色/继承事实。既有owner撤权测试显式创建PG角色以固定其非超级用户政策；内置information_schema尚无持久owner/grantor时acl_available=false，标准对象身份与布局仍可读。


## 表授权（目录任务19）

TablePrivileges分派至表ACL共享消费者；旧RelationPrivilege无列形式也走相同ACL事实，带列形式保留原适配器。角色身份读取供bootstrap管理路径惰性复用，不要求无关legacy角色已有完整PG属性。

表/列/约束标准视图的既有可见性消费者对有来源PG表ACL复用同一model-snapshot权限判断，保留owner独立可见及原精确列授权来源。权限集合与PG18 information_schema.sql一致：tables排除MAINTAIN，columns仅arwx，约束可见排除SELECT。避免PG表GRANT不再写native后导致既有标准目录漏行。

## 2026-11-06 列授权事实与查询（任务20）

TablePrivileges.columns将列ACL接入原SchemaUtility worker；标准column/table/constraint可见性优先使用新共享列事实，并保留旧native列桥接的历史行为。新PG列不从mysql.columns_priv推断ACL。历史RelationPrivilege局部API也转入同一TablePrivileges列事务，避免保留第二条写入事实路径。

## 类型授权（任务22）

任务22：同一PgStandardSchema记录新增type_acl_initialized及按数据库ID/类型OID保存的type_acl_overrides。新建标准记录显式初始化默认类型USAGE来源；serde历史缺字段为false，不在重连或读取时回填。owner事实与ACL独立。

任务23：同一 PgStandardSchema KV 记录新增函数 ACL 初始化来源标志、初始及数据库覆盖映射，只有新初始化设置默认来源；历史缺字段不回填。命名空间事实应用当前库函数 owner/ACL 覆盖。FunctionPrivileges 分派到共享 pg_function，ALTER FUNCTION OWNER 同事务改写显式 ACL，保持身份和库隔离。

## 2026-11-07 目录任务26：真实函数签名可见性

标准记录新增serde缺省扩展声明，旧记录不伪造对象；查询快照仅合并本库和本连接临时对象。原schema DROP事务拒绝真实函数依赖，rename沿稳定namespace ID读取当前名。


## 2026-11-07 表空间空关系策略（任务28）

PgStandardSchema新增按database ID保存的tablespace_catalog_acls，字段serde(default)兼容旧记录；pg_namespace_facts只提取当前库的覆盖到serde(skip)临时事实。虚拟关系既有PUBLIC SELECT默认保留，显式GRANT/REVOKE使用原KV记录。为ABS-ACL夹具所需public schema授权，显式管理员GRANT/REVOKE可在已显式赋owner、默认标记已知、现有集合仅含PUBLIC时迁移其存储权限集合；读取、未知历史集合均不自动迁移。


## 2026-11-07 任务29外部对象空关系

在现有PgStandardSchema的foreign_catalog_acls保存按database ID及已注册目录名的显式ACL覆盖，serde(default)兼容旧记录；foreign_catalog_acl为serde(skip)当前库只读事实。默认不创建FDW对象或写入对象选项，不做读时迁移。由cat14_29真实跨连接与跨库撤权验证。


## 2026-11-07 任务30：行安全策略门禁

PgStandardSchema的foreign_catalog_acls映射复用于已注册空pg_policy目录的按库ACL覆盖。保留历史序列化字段名及默认读取语义，不迁移旧记录；现有namespace事实过滤和DROP ROLE依赖遍历已经处理映射中的所有目录，无需新字段或新事务路径。

聚焦回归：`pg_catalog_test::cat14_30`及`pg_session_test::cat14_30_policy_parser`。

## 事务化 namespace 写入（PG 事务身份批次 3）

`pg_namespaces` 的同一读改写闭包接受 `&mut dyn kv::Transaction`。有活动会话事务时使用该事务，目录与权限自身读取包含其未提交写入；无活动事务时使用既有 `RunInNewTxn` 原子提交及重试。各行的可空 `xid` 来自唯一 `ConcreteSession::pg_transaction_xid`；历史行不反推身份，只有实际改变的行更新版本，幂等 ACL 与其他 schema 保留版本。

`SessionState.pg_namespace_dirty` 让会话提交复用 namespace 与 canonical writer 锁，锁只跨提交尝试持有。namespace 映射键和全局身份分配键加入既有 mock-store 冲突检查；真实 TiKV 仍在 prewrite 验证。冲突传给用户并由新事务重读后重试，禁止重放旧的整张映射。提交失败、回滚和断连走既有 KV 清理路径。schema 不进入 native infoschema，无新增 backfill 或 MySQL DDL 变化。

server 仅对 CREATE SCHEMA 及 namespace ACL 的具体解析类别解除事务门禁；其他 GRANT/REVOKE、DROP/ALTER SCHEMA 和其他 DDL 保留原门禁。聚焦验证 `pg_catalog_test::cat14_59_namespace_atomic` 使用真实 Domain、SQL driver、两个 root 写连接及非 owner LOGIN reader，验证提交、回滚、失败清理、同库映射冲突及重试后的其他 schema 保留。目录 `xmin` 的 wire 类型和投影已由批次 4 接线，见 pg_catalog.rs.md 与 pg_result.rs.md。

`PgNamespaceFact.xid: Option<u32>` 只暴露持久行版本，临时行与缺字段的历史行保留 None。`runtime::pg_schema_test::cat14_59_namespace_transaction_versions` 验证自身读取的版本、跨会话提交后版本和回滚清理，独立验证目录 wire 投影之前的持久事实。


## namespace 初始发布版本（PG 身份批次 4）

显式 `pg_initialize_standard_schema[_with_types]` 在标准声明就绪后检查当前数据库的 PgNamespaces。仅不存在映射时通过唯一 pg_allocate_xid 预留身份，再在原有 KV 重试事务中原子发布 public、pg_catalog、information_schema 及同一 XID；全新映射同时记录标准初始化的 root owner 与默认 ACL，供原请求读取 owner。事务内再次检查，遇到并发已发布映射时保留现值。重复启动和目录读取不分配；已有映射缺失 xid 不补造历史。初始化提交失败不会暴露未提交版本，预留号码允许形成空洞。

默认 ACL 的 PUBLIC grantee 是 OID 0；legacy usage/create 名字集合中的 PUBLIC 不构成 quoted "PUBLIC" 角色的依赖。真实同名角色和 grantor/grantee 继续按稳定 OID 校验，owner 依赖检查保持。

## 2026-11-12 数据库/schema 注释与 internal 注册

PgStandardSchema 的 database_comments 按数据库原生 ID 保存共享注释，namespace_comments 按数据库/namespace ID 保存局部注释；两者保留 serde(default) 以兼容旧记录。CatalogComment 使用原元数据 KV 事务，验证真实对象及 owner/管理员，NULL/空串删除。非管理员的授权来源加入同值写冲突保护；namespace 字段和 XID 不变。目录投影只读取活跃身份，删除重建不继承旧注释。

internal_language_owner 只在新的标准对象注册事务记录；旧字段缺失不会在启动或读取时补出。InternalLanguage 允许管理员对已有 internal 显式登记 root owner，以表示已声明的默认无显式 ACL；其他语言/owner 或用户授权接口仍拒绝。此字段与目录关系的 SELECT ACL 无关。所有新元数据管理命令在显式用户事务内拒绝，未引入新提交协议。

## btree 注册 owner（表列内省任务5）

`PgStandardSchema.btree_registration_owner` 在新建标准对象的同一KV事务中记录真实bootstrap角色OID，为server中已验证的有界btree类/族注册提供独立owner来源。该字段与标准视图owner、namespace owner及internal语言owner独立；serde缺省为None，旧记录在重新初始化/重载时不补造。类与族的固定身份及实际键声明关联在pg_catalog共享注册来源中维护，不增加索引或事务子系统。近邻持久化回归为 `cat14_59_catalog_fact_persistence_and_legacy_registration`，真实服务消费者为server的 `cat60_index_registration`。

## PostgreSQL 18 持久 SQL 函数（定义与依赖任务 3）

`PgStandardSchema.sql_functions` 按既有全局分配器派生的函数 OID 保存定义，快照只保留当前数据库的定义。当前库的 EXECUTE ACL 复用 `function_acl_overrides`。定义与 ACL 一起提交，schema DROP 事务把持久 SQL 函数与既有回调声明都视为 schema 依赖。schema 名从同一快照的稳定 namespace ID 解析。函数定义变更验证 namespace 版本，并将原 namespace 值加入同一 KV 写集以避免并发删除或授权变更绕过验证。

旧记录缺少 `sql_functions` 时解码为空映射，空映射省略序列化。新增存储与定义数量及源码长度成正比，沿用标准对象单条 JSON 记录的读改写，写入会重编码整条记录。定向 KV 生命周期测试为 `runtime::pg_function_test::cat61_definition_persistence`。
