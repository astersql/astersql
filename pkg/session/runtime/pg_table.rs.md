# `pkg/session/runtime/pg_table.rs`

TableInfo表授权事实的共享消费者。复用PgDatabaseFact的校验、成员继承、ACL编码以及update_object_acl委派/撤权算法；没有第二套账户、角色OID或ACL持久系统。

权限位依次为INSERT/SELECT/UPDATE/DELETE/TRUNCATE/REFERENCES/TRIGGER/MAINTAIN，aclitem文本按arwdDxtm顺序。default_acl只在完整owner默认事实一致时输出SQL NULL；显式空数组输出{}，缺源、损坏身份、选项超出权限及缺owner均0A000。owner固有grant authority不会变成不可撤销的普通权限。

pg_has_table_privilege对用户省略/name/OID与对象text/OID共六种组合统一求值；严格NULL先于来源读取，缺名称42P01、无目标OID为NULL、无效权限22023，逗号权限全部校验后按任一判定。名称解析保留引号、大小写和双引号转义，未限定对象采用有效search_path。对象OID与pg_class稳定身份映射一致。

pg_table_privilege_command在现有PG namespace DDL锁下、通过canonical metadata事务读取最新ACL并原子写回。GRANT/REVOKE保存真实有效grantor/grantee、PUBLIC及grant option，RESTRICT失败不提交，CASCADE按共享权限位撤销委派。pg_table_access接实际SELECT及写入权限；未知legacy记录保留原native执行路径，但目录和PG权限查询不声称其ACL可用。

测试：server pg_catalog_test::cat14_19使用真实非root连接、Q/扩展协议和实际GRANT/REVOKE/DML；runtime独立pg_table_test::cat14_19_table_acl_provenance_atomicity_and_lifecycle验证真实持久模型损坏、失败原子性和生命周期。完整用户sequence授权、跨事实并发快照及所有客户端UI仍归后续专项；列ACL实现见下文任务20。

表名重载显式schema解析检查调用者的真实namespace USAGE，缺schema为3F000、无USAGE为42501；OID重载仍只查询目标表授权，与PG18 convert_table_name/LookupExplicitNamespace及双参考端采样一致。该namespace门禁不隐藏公开relacl目录行。

## 2026-11-06 列授权事实与查询（任务20）

新增pg_column_acl_fact/pg_column_acl_text/pg_has_column_privilege，共享表ACL角色闭包、校验和codec。列合法权限arwx，表级或对应列级授权按任一判定；has_column_privilege支持省略/name/OID用户、text/OID表和name/int2属性号，has_any_column_privilege消费同一事实。NULL严格传播，缺OID/无效属性号NULL，缺名称42P01/42703，非法权限22023。列GRANT/REVOKE沿TablePrivileges.columns和既有metadata-only事务；表grant option可授权列委派，RESTRICT/CASCADE检查表及列依赖。真实SELECT逐引用列校验（空引用至少任一列），INSERT/UPDATE显式目标接列权限。按任务20明确目标，撤表级普通权限保留直接列授权；PG18参考此分支实际会移除同种列权限，交接明确记为兼容性差异。

## 2026-11-06 序列授权事实与查询（任务21）

序列复用TableInfo.PostgreSQLAcl与PgDatabaseFact，权限位USAGE/SELECT/UPDATE为1/2/4，文本输出顺序rwU。default_sequence_acl持久保存owner默认权限，严格校验default标记；relacl、has_sequence_privilege与实际nextval/currval/setval消费同一事实。TablePrivileges.sequence保留显式ON SEQUENCE类别检查；委派、PUBLIC、grant option及RESTRICT/CASCADE继续复用共享原子更新器。旧PgSequenceAcl缺失grantor/option来源，停止消费且不自动升级；旧对象缺来源0A000。原has_table_privilege对序列的有界拒绝保留，避免把INSERT位误当USAGE。独立测试cat14_21与runtime::pg_table_test::cat14_21_sequence_acl_provenance_atomicity_and_lifecycle。

## 类型授权（任务22）

任务22：将既有table_name_parts仅扩至session runtime模块可见，供类型名称解析共享引号与限定名规则，避免第二套标识符解析。

## 2026-11-07 目录任务26：真实函数签名可见性

共享PG_SYSTEM_RELATIONS为既有目录和真实可见性工厂提供同一目录身份，原表/列ACL不变。


## 2026-11-07 表空间空关系策略（任务28）

pg_tablespace这一已注册虚拟目录关系的GRANT/REVOKE复用PostgreSQLRelationAcl、update_object_acl和角色闭包，保留grantor/grantee、PUBLIC、grant option、RESTRICT/CASCADE语义。显式pg_catalog与未限定名称按有效路径绑定，用户同名表不混淆。覆盖保存在现有PgStandardSchema中，按库隔离；provider执行pg_empty_catalog_select，在空关系及LIMIT 0时仍先检查权限。不是存储空间对象owner/ACL实现，也不扩展其他虚拟关系。


## 2026-11-07 任务29外部对象空关系

把任务28既有虚拟目录ACL分支局部复用于pg_foreign_data_wrapper/server/table；共享导出更名为pg_empty_catalog_select，只接受这三类及pg_tablespace。默认PUBLIC SELECT，显式覆盖继续复用PostgreSQLRelationAcl、update_object_acl、grantor/grantee/grant option和角色继承，表空间存储格式保持兼容。PG_SYSTEM_RELATIONS登记wrapper 2328以支持真实系统关系来源与OID反查。独立行为回归server::pg_catalog_test::cat14_29。


## 2026-11-07 任务30：行安全策略门禁

已注册虚拟pg_policy加入既有空目录SELECT/GRANT/REVOKE白名单，复用当前角色闭包、PUBLIC默认SELECT、grant option及RESTRICT/CASCADE；ACL继续保存到现有按库/目录名的映射，无第二套授权模型。普通用户不能用目录零行绕过权限，prepared重执行消费当前授权。

聚焦回归：`pg_catalog_test::cat14_30`及`pg_session_test::cat14_30_policy_parser`。


## 2026-11-13 目录行更新粒度

Table-level GRANT/REVOKE records the writer PG XID only on an already known relation row in the same ACL transaction. PostgreSQL 18.4 and 18.6 rewrite this row even for repeated same-value GRANT; attribute/index/constraint versions are retained. Errors abort both ACL and version changes. Column ACL version maintenance and generalized ALTER behaviors are outside this focused ordinary-table fixture.
