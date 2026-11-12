# `pkg/session/runtime/pg_database.rs`

共享PostgreSQL角色身份、成员边及数据库owner/连接策略的持久事实提供者。角色OID复用PgDatabaseRoleIds，原生账户和成员图仍是身份/成员存在性的来源；旧属性缺源不从当前调用者或MySQL超级权限推断。

## 数据库ACL

`Access`沿既有`PgDatabaseConnect`键扩展可空ACL条目和default_acl标志。旧记录没有ACL为未知；PG新建库在建库事务中明确登记默认ACL，由持久owner展开PUBLIC的TEMPORARY/CONNECT和owner全部普通权限。默认ACL投影NULL，后续显式授权保存真实grantor/grantee、三种权限及各自grant option，显式空数组不等于默认NULL。

`PgDatabaseCommand::Connect/Privileges`在现有事务中验证角色、选择真实owner/继承grantor、写入或撤销条目；grant option撤销按RESTRICT拒绝悬空委派或按CASCADE清理依赖。owner变更更新ACL两端并合并重复条目，角色删除拒绝遗留ACL引用。旧CONNECT策略仍可由原管理员维护，但不升级成虚构的完整ACL。

`PgDatabaseFact::has_privilege`与`pg_has_database_privilege`对接角色USAGE继承闭包、PUBLIC、显式PG超级用户及owner固有grant authority。普通owner权限仍可撤销。权限字符串先完整校验再应用逗号任一语义；NULL严格传播、数据库不存在OID返回NULL、名称不存在/错误权限保留PG SQLSTATE。`acl_text`分别处理角色名和数组转义。

`pg_require_database_privilege`供实际CREATE SCHEMA/TEMP分配复用；CONNECT消费者沿can_connect读取同一ACL。所有缓存限于当前执行，不创建第二套会话授权状态。bootstrap root维护历史库仍沿既有边界；历史ACL未知的目录/函数读取保持0A000。

验证入口：server真实Domain、ConcreteSessionDriver与PgService回归`pg_catalog_test::cat14_17`，共享回归`runtime::pg_database_test`。并发ACL/成员快照一致性仍沿后续专项目标，未新增全局原子快照保证。

旧数据库单纯策略读取不要求完整PG角色快照；角色事实惰性加载到确需继承/ACL判定的路径。损坏ACL/未知身份在写操作前及事务提交前验证，授权失败不产生部分写入，回归通过真实KV故障注入保留这一边界。

PUBLIC受让者保存显式角色规格标志，与引号中的真实角色名"PUBLIC"分开；后者使用稳定角色OID，不能扩大为全体授权。

## 命名空间授权（目录任务18）

update_object_acl从既有数据库授权写入逻辑提取，供数据库与namespace同用真实grantor选择、权限选项、递归RESTRICT/CASCADE和01007/01006通知。返回实际可写权限标记，避免无grant option的空操作将默认NULL物化。acl_text_with_modes仅参数化UC/CTc字符顺序，保留原角色/数组两层引用规则；namespace适配复用同一has_privilege，不引入第二套继承解释。DROP ROLE在现有逐库检查中读取PgNamespaces的owner和ACL稳定身份，依赖存在2BP01。

目录任务18增加cat14_18_database_acl_admin_ignores_unrelated_legacy_roles：真实KV移除无关历史原生账户的PG身份映射，管理员仍能进行不依赖其声明的数据库授予；提取算法保留root调用的惰性角色读取。该测试先取得运行期0A000红灯，再以同输入确认修复，避免共用schema算法引入数据库回归。


## 表授权（目录任务19）

PgDatabaseGrant重导出共享模型类型并保留旧序列化结构。has_privilege_mask/validate_acl_mask复用同一成员继承和角色声明逻辑，各对象调用方约束合法权限位；数据库仍为7。共享update_object_acl遍历全部8位，owner固有grant authority独立于普通ACL。DROP ROLE阻止关系ACL悬空引用并返回2BP01。

## 2026-11-06 列授权事实与查询（任务20）

update_object_acl_with_authority接收同对象上层表授权作为列grantor选择和撤权闭包的authority，只在本列entries中写入，避免复制或混入表ACL。原update_object_acl保持原调用语义。DROP ROLE同时检查持久列ACL中grantor/grantee依赖。

## 类型ACL依赖（任务22）

DROP ROLE沿已有按活跃数据库扫描的事务检查类型owner与grantor/grantee引用，有依赖返回2BP01，不留下悬空ACL身份。类型事实仍保存在原PgStandardSchema记录，不另存角色依赖表。

任务23：DROP ROLE 在原事务的活跃数据库依赖扫描内检查函数 owner、显式 ACL grantor/grantee，拒绝悬空引用。


## 2026-11-07 表空间空关系策略（任务28）

validate_database_acl开放到同级runtime模块供虚拟目录ACL复用，不改变校验算法。DROP ROLE复用现有跨库依赖扫描，检查活跃数据库的表空间目录ACL grantor/grantee，防止悬空角色引用；KV读取错误保持传播。


## 2026-11-07 任务29外部对象空关系

既有DROP ROLE依赖扫描读取当前活跃数据库对应的foreign_catalog_acls，拒绝删除仍作grantor/grantee的角色（2BP01），保留KV错误。回归cat14_29分别验证三个目录的group依赖；不引入FDW对象owner生命周期。

## 2026-11-12 显式 bootstrap 与历史数据库 ACL 声明

`PgRoleCommand::DeclareBootstrap` 只由管理员显式调用，为尚无属性的 root 保存已批准的开发管理员声明：LOGIN/SUPERUSER/CREATEDB/CREATEROLE/INHERIT，NOREPLICATION/NOBYPASSRLS，连接上限 -1。身份与成员边保持，已有声明不覆盖，原生过期状态仍由已有事实门禁处理；普通认证和读取不迁移。

`PgDatabaseCommand::AdoptAcl` 只由 root 按数据库显式执行。在原 owner/CONNECT 元数据事务中，仅对 ACL 缺失记录保存 owner 全部普通权限、已知 PUBLIC/角色 CONNECT，各 grant option 为 0，默认标记为 false。不推断旧 TEMP/CREATE，不影响 MySQL 权限；已有完整 ACL 和后续授权保持。身份、权限位与授权者仍经原校验，失败不发布部分记录。
