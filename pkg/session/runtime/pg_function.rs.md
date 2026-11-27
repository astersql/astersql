# pg_function.rs

函数 EXECUTE 的共享持久授权消费者，范围限 PG_INTROSPECTION_FUNCTION_IDENTITIES 三条实际注册原语。沿 PgStandardSchema 的初始化来源标志、逐数据库显式 ACL 与 owner 构造 PgDatabaseFact，目录 proacl、has_function_privilege 和实际执行使用同一事实。默认 owner/PUBLIC EXECUTE 的 ACL 投影为 SQL NULL；显式空 ACL 为 {}。旧记录缺字段保留未知并返回 0A000。

完整 text 输入按函数名与 oid 输入签名解析，拒绝不同重载；OID 输入按本端注册身份查找。权限仅 EXECUTE，逗号项全部验证后按任一匹配。GRANT/REVOKE 复用 update_object_acl 的 grantor、成员继承、RESTRICT/CASCADE 与 grant option 规则；不引入第二套授权引擎。角色删除检查 owner/grantor/grantee 引用，owner 转移改写并合并显式 ACL。

独立测试：pg_catalog_test::cat14_23（真实非root服务协议）与 pg_schema_test::cat14_23_historical_function_acl_is_not_backfilled（真实KV缺源）。未开放任意用户函数、扩展例程或完整 CREATE FUNCTION。

## 2026-11-07 目录任务26：真实函数签名可见性

注册验证真实namespace CREATE/owner与callback类型，复用PgStandardSchema和NextGlobalID事务保存稳定身份；临时声明归原会话。卸载具体OID并移除ACL，重建新OID，缺工厂可按原实现ID显式重连。普通调用与可见性共用namespace/path/OID声明，回调前检查真实EXECUTE并注入当前认证身份/活跃角色及共享权限；运行时scope以weak Domain生命周期区分，防止地址复用命中旧工厂。

动态权限的principal遵循PG SET ROLE，并复用pg_inherited_privileges及显式声明的继承闭包；认证User与ActiveRoles提供者仍保持真实连接身份/激活列表。INHERIT FALSE不借用角色授权，显式SET允许使用该角色直接授权；没有新建授权系统。

普通解析、Parse/Describe与协议拆句仅接收当前数据库/连接登记名；namespace、完整输入OID及EXECUTE仍在共享事实解析。正式回调不缓存对象绑定；PG在prepared计划退到另一schema后新增同名函数的依赖失效时机不在此局部实现范围，参考夹具以实际改变路径并执行一次后重验。

## PostgreSQL 18 定义与依赖任务 3

调用方先初始化标准 schema，再使用 `astersql_session::runtime` 的 `PgSqlFunctionSpec` 提交一个输入类型 OID、可空参数名、返回类型 OID、语言、安全模式及原始源码。输入和返回均为 integer（23），语言规范化为 `sql`，安全模式为 invoker。字符串体保留传入字节（包括空白和分号）。PostgreSQL 解析器验证单条无关系读取的单列 SELECT。可用表达式为该命名参数、`$1`、整数、NULL、括号、正负号与整数算术 `+ - * / %`。任务 4 可通过 `PgSqlFunctionSpec::parse_expression() -> SessionResult<ast::ExprNode>` 用同一文法取得投影 AST。

`ConcreteSession::pg_create_sql_function(schema, name, spec) -> SessionResult<i64>` 接收当前数据库已解析的持久 schema 及已按 PostgreSQL 规则处理的标识符，在当前有效角色有 schema CREATE 时提交定义及默认 EXECUTE ACL，返回全局分配的本端 OID。owner 取当前有效角色的真实 OID。SQL 定义及回调声明可以在不同库或 schema 使用相同签名，同一库同一 schema 的相同签名返回 42723。

`ConcreteSession::pg_drop_sql_function(schema, name, arguments: &[u32]) -> SessionResult<i64>` 使用精确输入签名，要求 schema USAGE，且由有效 owner 或 bootstrap root 删除。成功返回被删 OID，并同时清除关联 ACL。找不到签名返回 42883。schema 不存在返回 3F000，schema 或 owner 权限不足返回 42501，owner 不存在由角色层返回 42704。非法函数或参数名返回 42602，解析错误返回 42601，暂不支持的定义、临时 schema、非 PG 会话及事务内定义变更返回 0A000。并发 schema 变化返回 40001。其他存储失败沿用 SessionError 的 KV 错误上下文。

使用同一次 `ConcreteSession::pg_namespace_facts()` 的结果调用 `pg_sql_function_definitions(&namespaces)` 枚举本库的 `&PgSqlFunctionDefinition`，按 `namespace` 和 `spec.argument_type` 绑定，按 `oid` 关联目录。读取 `pg_sql_function_acl(&namespaces, oid)` 可取得该记录在同一快照中的 EXECUTE ACL，其默认 grantor 为持久 owner，grantee 为 owner 和 PUBLIC（0）。回调入口继续使用 `pg_extension_declarations`。任务 4 接入求值，任务 5 接入 SQL DDL，任务 6 接入 pg_proc 和反解。

## PostgreSQL 18 有界 SQL 标量函数执行

普通查询以本库的持久 SQL 定义和已注册回调为候选，按 namespace、search_path 与输入签名选择实际 OID。SQL 定义沿用 `GRANT/REVOKE EXECUTE` 的事实和角色校验。调用时从持久源码解析投影 AST，在解析校验后把命名参数和 `$1` 绑定到同一个可空 int4 值槽。

执行只接纳 int4 范围字面量、NULL 和上述整数算术。每级运算检查 int4 范围，中间溢出返回 22003，除零返回 22012。NULL 输入仍执行函数体，因此与入参无关的非 NULL 常量可正常返回。调用重新读取定义与权限并解析函数体，DROP 后重建会取得新的 OID 和源码。回调继续使用独立的 Domain 注册表。
