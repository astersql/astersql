# `pkg/server/pg_session.rs`

## 文件定位

`PgSession` 保存连接私有的 schema 搜索顺序；默认值为 `public`，可设置为 `public`、`pg_catalog` 的无重复组合或空列表。

## 核心职责

- `SessionQuery::parse` 使用 `pg_catalog_query::lex` 的有界词法规则，从普通 SQL 中严格识别 `SHOW/SET/RESET search_path`、`current_schema()` 和 `current_database()`，并区分“不是本模块语句”与“形似支持语句但语法/能力不合法”。
- `PgSession` 保存连接私有的 schema 搜索顺序；默认值为 `public`，可设置为 `public`、`pg_catalog` 的无重复组合或空列表。
- `PgSession::execute` 实施状态变更或构造单行结果。`current_database()` 不缓存数据库名，而是通过 `TiDBContext` 执行 `SELECT DATABASE()`；`current_schema()` 读取当前路径首项。
- `SessionQuery::metadata` 和 `command` 为简单/扩展协议提供统一的列描述与 CommandComplete 命令标签，使这些本地会话操作无需注册原生 prepared statement。
- `has_public`、`public_precedes_catalog` 和 `schema` 将当前路径传给 `pg_name` 与 `pg_catalog`，控制未限定原生关系是否可见、`public` 表是否遮蔽隐式 `pg_catalog` 关系，以及目录查询中的当前 schema。

## 主要符号

- `SessionQuery`：crate 私有、可克隆的语句分类。`Show` 返回路径文本；`Set(Vec<String>)` 替换路径；`Reset` 恢复默认；`Schema(String)` 和 `Database(String)` 保存结果列标签，而不是 schema/database 值。
- `PgSession { path: Vec<String> }`：连接私有状态容器。`Default` 建立 `vec!["public"]`；字段不对模块外暴露，所有观察和修改都经过方法。
- `PgSession::public_precedes_catalog`：只有路径中同时显式出现 `public` 与 `pg_catalog` 且前者索引更小时才返回真。若省略 `pg_catalog`，注释说明它按 PostgreSQL 规则隐式先于用户 schema 搜索，因此不会把 `public` 当成先行项。
- `PgSession::has_public`：告诉 `pg_name::adapt/rewrite` 是否允许把未限定原生关系映射到当前 TiDB database；路径不含 `public` 时，未限定原生关系应保持隐藏。
- `PgSession::schema`：返回路径首项，空路径返回 `None`；该值同时支持 `current_schema()` 和目录查询的 `current_schema`。
- `PgSession::execute`：唯一状态执行入口，返回 `ConnResult<QueryResult>`；结果总是附带 `context.state()`。
- `SessionQuery::{command, metadata, parse}`：分别提供协议命令名、prepared/row description，以及严格分类和 SQLSTATE 错误。

## 执行流程

1. `SessionQuery::parse` 先调用共享 `lex`。词法失败被当成 `Ok(None)`，让正常 SQL 解析/执行链决定最终语法错误；仅删除一个末尾分号，因而不会接受拼接的第二条语句。
2. 对 `SHOW search_path`、`RESET search_path`，令牌必须恰好两个；多余令牌返回 `42601`。`SET search_path` 必须使用 `TO` 或 `=`；单个 `DEFAULT` 转为 `Reset`，单个空字符串转为 `Set([])`。
3. 普通 SET 列表必须以 schema、逗号、schema 交替。schema token 可来自未引号单词、双引号标识符或字符串，但值只允许精确的 `public`/`pg_catalog`，并拒绝重复项。
4. SELECT 分类允许可选的 `pg_catalog.` 前缀，只接受无参数的 `current_schema()` 或 `current_database()`；可选 `AS`，以及一个 word/quoted alias。函数之后仍有令牌（例如 `FROM`）时返回 `Ok(None)`，交由目录或原生查询路径处理。
5. 简单协议命中后，`pg_conn.rs` 立即调用 `PgSession::execute`、用 `command()` 写结果，并发送 ReadyForQuery。解析得到 SQLSTATE 错误时直接写 ErrorResponse，路径保持不变。
6. 扩展协议在 Parse 时用 `metadata()` 保存列描述且不调用原生 `prepare_statement`；Bind 把查询克隆进 portal；Execute 首次真正调用 `self.session.execute`。因此已 Parse 的 `current_schema()` 会观察到其后执行的 SET，而不会冻结旧值。
7. `execute` 对 Show/Schema/Database 产生一行一列，对 Set/Reset 产生零行零列；最后使用同一份 `metadata`、`context.state()` 和默认的其余 `QueryResult` 字段返回。

## 数据与状态

`PgSession.path` 是有序 `Vec<String>`，顺序同时影响 `current_schema()`、目录名遮蔽和名称改写。有效元素由解析器限制为 `public` 与 `pg_catalog`，且不可重复；空向量是受支持状态，对应 `SET search_path TO ''`，此时 `schema()` 为 `None`、`current_schema()` 返回 SQL NULL、`SHOW` 返回空文本。`Reset` 通过重新赋值 `Default` 恢复单元素 `public`。

每条 PostgreSQL 连接在 `pg_conn.rs` 中建立一个 `Extended`，后者内含一个默认 `PgSession`；测试用两条 socket 证明一条连接的 SET 不影响另一条。`SessionQuery` 本身只保存解析结果，可安全克隆到 statement/portal；真正可变状态只在 Execute 时由 `&mut PgSession` 修改。

返回元数据使用现有 MySQL/TiDB 内部表示：有结果的 Show/Schema/Database 建立一列 `ColumnInfo` 和一个 `NativeType`，内部类型码为 253、charset 45、长度 64；PG 线协议转换由后续 `pg_result` 完成。Set/Reset 的元数据列为空。`statement_id` 和参数数目均为 0，因为本地会话命令没有后端 prepared statement 资源。

## 依赖与调用关系

上游直接调用点包括：`pkg/server/pg_conn.rs` 的简单查询分流；`pkg/server/pg_extended.rs` 的 Parse、metadata、command、portal clone 与 Execute；`pkg/server/pg_catalog.rs::parse_session_with_types` 调用 `public_precedes_catalog`，并在执行 portal 前由 `pg_extended.rs` 用 `schema()` 注入当前 schema；`pkg/server/pg_name.rs::adapt` 调用 `has_public` 决定原生关系改写。

下游只依赖同 crate 的窄接口：`pg_catalog_query::{lex, Token, ParseResult}` 提供 PostgreSQL 兼容词法和 `(SQLSTATE, message)` 错误；`conn::{TiDBContext, QueryResult, PreparedMetadata, ColumnInfo, NativeType, Value}` 提供引擎查询、协议状态与结果模型。Database 分支还创建一次新的 `CancellationToken` 调用 `context.execute_query("SELECT DATABASE()", false, ...)`。

`pkg/server/Cargo.toml` 将该代码归入 `astersql-server`，并声明对 session、sessionctx、parser、infoschema 等 workspace crate 的服务器级依赖；本文件没有新增独立第三方 crate 或 feature gate。RustCodeGraph 能定位 `SessionQuery`、`PgSession`、`execute`、`command`、`metadata`、`parse` 等符号；精确 callers 查询未给出方法调用边，因此上述调用关系由调用点源码补证。

## 错误处理与边界

`ParseResult<Option<SessionQuery>>` 的三态是重要边界：`Ok(Some(_))` 表示本模块负责；`Ok(None)` 表示交给后续 SQL/目录链；`Err((state, message))` 表示已识别为会话语句但必须向 PG 客户端报错。SHOW/RESET 的尾随内容、SET 列表结构错误使用 `42601`；未知 schema、大小写不匹配的引号名和重复 schema 使用 `0A000`。测试表明错误不会改变已有路径。

实现刻意不是完整 PostgreSQL `search_path`：不支持任意 TiDB database/schema、`$user`、NULL、复杂 SET 表达式或重复项；只支持兼容层能可靠解释的 `public` 和 `pg_catalog`。`current_schema/current_database` 只接管最简单的独立投影；带 `FROM` 的调用必须由目录查询或后续改写处理，避免本地单行结果错误吞掉真实查询。

`lex` 失败返回 `Ok(None)`，并不等同于接受非法 SQL。Database 执行的引擎错误通过 `?` 原样进入 `ConnResult`；查询没有结果、首行或首列时有意退化为 `Value::Null`。本文件不验证 `public` 在 TiDB infoschema 中真实存在，因为它是 PG 兼容命名空间；`pg_query_test.rs` 明确验证 TiDB schema 列表中无需存在名为 public 的实际 schema。

## 并发与资源生命周期

本文件不创建线程、异步任务、锁、通道或长生命周期资源。状态所有权落在单连接的 `Extended.session`，协议处理循环通过可变借用串行修改；不同连接拥有不同 `PgSession`，无需同步原语。

SessionQuery 在扩展协议中的生命周期跨 Parse、Bind、Describe、Execute：statement 和 portal 各持有 clone，但 clone 不包含会话快照。Execute 时才读取/修改共享的连接级 `PgSession`，这是 named prepared statement 能看到后续 SET 的关键不变量。会话查询的 `statement_id == 0`，`pg_extended.rs` 在 reset/close/replace 时通过 `session_query.is_none()` 保护，避免把本地语句当作原生句柄关闭。

唯一临时引擎资源来自 Database 分支的同步 `execute_query` 和局部 `CancellationToken`，调用返回后即释放；本文件没有 response lifecycle。`QueryResult.state` 每次从当前 context 获取，使本地命令的事务状态仍与连接引擎状态一致。

## 与 Go 版本的对应关系

`pkg/server/Cargo.toml` 的 `package.metadata.porting.go-package = "pkg/server"` 给出包级对照，但 `pkg/server` 的 Go 文件中检索不到 `pg_session`、`search_path`、`current_schema` 或对应 PostgreSQL 会话实现，也不存在 `pkg/server/pg_session.go`。因此本文件不是同路径 Go 源的逐函数移植，而是 Rust 服务端新增的 PostgreSQL 协议兼容层；Go `pkg/server` 主要承载既有 MySQL 协议连接与执行服务。

后续对齐应以现有 Rust PG 协议测试和原生 context 行为为依据，不能假定存在尚未找到的 Go 等价实现。

## 扩展指南

新增会话语句时，应同时更新 `SessionQuery` 变体、`parse` 的严格边界、`command`、`metadata` 和 `execute`，并审计简单协议与扩展协议两条路径。凡是返回结果的变体必须保证 Parse/Describe 元数据与 Execute 结果列数、名称和类型一致；凡是本地执行的变体必须保持 `statement_id == 0` 语义，避免触发原生 prepared statement 关闭。

扩展 search_path 支持时，必须同步审计 `public_precedes_catalog`、`has_public`、`schema`、`pg_catalog.rs` 的隐式关系遮蔽和 `pg_name.rs` 的关系改写。任意 schema、`$user` 或大小写/引号规则不能只放宽解析器；还需证明该名字如何映射到 TiDB database/infoschema，并保持显式 `pg_catalog`、隐式 catalog、CTE 和原生表的优先级。

测试逻辑必须继续放在独立文件。解析器边界优先扩展 `pkg/server/pg_session_test.rs`；连接隔离、错误恢复、名称可见性与简单/扩展协议行为扩展 `pkg/server/pg_query_test.rs`；目录遮蔽扩展 `pkg/server/pg_catalog_test.rs`；Parse/Bind/Describe/Execute 的元数据或 portal 生命周期可补在 `pkg/server/pg_extended_test.rs`。重点兼容风险是客户端依赖的 SQLSTATE、列标签/类型、CommandComplete 标签、路径优先级和 prepared statement 的执行时状态。

## 整数参数元数据接线

本地会话 `metadata()` 的 `parameter_cast_oids` 为空，与零参数数目一致；不会创建或推断 engine 参数。

## 2026-10-26 文本族身份边界（任务21）

既有目录/会话类型的 NativeType 初始化明确设置 postgresql_text_oid=None，保持目录专用 wire 类型的原解释；仅为共享元数据新增字段所必需的局部接线。

## 2026-11-06 有界成员授予

`SessionQuery::RoleUtility(PgRoleCommand::Membership)`接受单角色/单接收者的`GRANT role TO member [WITH ADMIN TRUE/FALSE, INHERIT TRUE/FALSE, SET TRUE/FALSE]`（含ADMIN OPTION）与`REVOKE role FROM member`。使用既有PG词法器保存引号身份，重复或非法选项在写入前拒绝。对象权限GRANT由原处理器负责。

执行复用共享会话、native账户/角色图、mysql.role_edges及现有角色持久元数据。新边的INHERIT默认取接收者保存的声明，SET默认为true、ADMIN默认为false；更新仅替换显式选项。成员行与属性同事务提交后发布现有角色缓存；拒绝环、未知角色、非管理员和事务内角色管理。该局部接口不开放多授予者/GRANTED BY/任意委派角色管理。SET ROLE查询每跳SET选项；旧native边未声明SET时为0A000，保留原身份/OID，不把边存在性提升为SET授权。


## 类型 owner 局部入口（目录任务15）

有限ALTER TYPE/DOMAIN [schema.]name OWNER TO role沿PgSchemaCommand::TypeOwner进入现有session worker与共享KV元数据，不开放CREATE TYPE/DOMAIN。标识符复用已有词法器，完整保留引号名字；更新限已注册类型，管理员显式补齐旧owner，不从视图或当前reader推断。事务内按现有metadata DDL边界拒绝，避免独立事务写入逃逸ROLLBACK。


## 三原语显式 owner（目录任务16）

有限ALTER FUNCTION [pg_catalog.]name([pg_catalog.]oid) OWNER TO role沿已有SchemaUtility worker进入共享pg_function_owner，仅三条已有内省原语可以登记/转移。复用稳定角色OID和管理员检查，未知函数42883、未知角色42704、非管理员42501；其他签名或复合尾部0A000，不吞掉后续语句。命令标签ALTER FUNCTION，事务内沿既有DDL边界拒绝，不引入用户函数创建或任意函数执行子系统。新初始化逐函数owner由共享KV初始化事务持久登记，旧记录仅允许显式迁移，不由SQL目录读取回填。


## 2026-11-06 数据库授权事实与查询

数据库GRANT/REVOKE适配在既有DatabaseUtility中识别CONNECT/TEMPORARY/CREATE、逗号列表、WITH GRANT OPTION及REVOKE GRANT OPTION FOR和RESTRICT/CASCADE；沿共享Access命令写入。PgSession暂存本次命令的01007/01006通知，执行前清空、响应时一次消费。

聚焦行为回归：`pg_catalog_test::cat14_17`。

PUBLIC受让者保存显式角色规格标志，与引号中的真实角色名"PUBLIC"分开；后者使用稳定角色OID，不能扩大为全体授权。

## 命名空间授权（目录任务18）

有界数据库GRANT/REVOKE解析器同时接收ON SCHEMA的USAGE/CREATE/ALL、真实引号PUBLIC、WITH GRANT OPTION与选项撤销RESTRICT/CASCADE。SchemaUtility::Privileges通过共享session worker返回01007/01006通知，命令标签GRANT/REVOKE；其他schema操作保持原入口。


## 表授权（目录任务19）

TablePrivileges沿现有SchemaUtility worker/通知通道；有界单表单受让者语法支持ALL/逗号权限、WITH GRANT OPTION、REVOKE GRANT OPTION FOR及RESTRICT/CASCADE，PUBLIC规格与引号角色区分。原列授权适配器保留，完整列ACL归后续任务。

## 2026-11-06 列授权事实与查询（任务20）

原有有界TablePrivileges语法新增单一权限列列表（支持多列）、WITH GRANT OPTION、REVOKE GRANT OPTION FOR及RESTRICT/CASCADE；正式列授权不再落入仅root旧native桥接。不同权限使用不同列列表仍要求拆为单独语句，不把列表并集扩大权限。

任务21：显式ON SEQUENCE授权语句进入既有TablePrivileges解析/执行链，保留sequence类别标记，接受ALL、grant option和RESTRICT/CASCADE；序列分配/DDL语句仍走原pg_sequence适配器。

## 类型授权（任务22）

任务22：有限GRANT/REVOKE ON TYPE/DOMAIN语法沿原对象ACL处理器接PgSchemaCommand::TypePrivileges；同样保留PUBLIC与带引号同名角色区分、WITH GRANT OPTION和RESTRICT/CASCADE。

ON DOMAIN逐项校验注册类型类别：非域为42809；ON TYPE数组仍由共享层拒绝0LP01，避免修改元素权限之外的数组自身ACL。

任务23：现有对象授权解析器新增 ON FUNCTION，完整限定/未限定函数名后要求唯一 oid 或 pg_catalog.oid 输入；不同重载返回42883。GRANT/REVOKE、PUBLIC、WITH GRANT OPTION、RESTRICT/CASCADE 经 FunctionPrivileges 交原共享 worker，保留 notice 与命令标签。

## 2026-11-07 目录任务26：真实函数签名可见性

函数GRANT/REVOKE携带完整有界输入OID序列（oid/int4/int8/text），共享ACL消费者按真实对象签名匹配，不能误授另一重载。


## 2026-11-07 表空间空关系策略（任务28）

在已有PG lexer和SessionQuery::parse入口中，于序列适配器和原生写入之前拒绝CREATE/ALTER/DROP TABLESPACE及对象显式TABLESPACE子句，SQLSTATE 0A000。词法判断保留引号、字符串、注释及列声明语义；无宿主路径访问或空间对象创建。cat14_28覆盖表/索引/临时表/ALTER与引用名。


## 2026-11-07 任务29外部对象空关系

有界lexer在原生解析或写入前对CREATE/ALTER/DROP SERVER、FOREIGN DATA WRAPPER、FOREIGN TABLE返回0A000。错误仅描述能力，不含输入SQL或选项值；普通表/列的同名标识符、字符串和注释不触发。独立解析边界回归cat14_29_foreign_object_parser，真实服务回归cat14_29。


## 2026-11-07 任务30：行安全策略门禁

SessionQuery::parse在原生解析/副作用之前拒绝CREATE/ALTER/DROP POLICY及ALTER TABLE的ENABLE、DISABLE、FORCE、NO FORCE ROW LEVEL SECURITY，统一0A000。词法识别跳过ONLY、带引号和限定关系名、继承星号，并在顶层逗号识别后续action，避免前序ADD COLUMN先执行。普通同名表/列、字符串和注释保持既有分派。该能力边界不建设RLS执行器。

聚焦回归：`pg_catalog_test::cat14_30`及`pg_session_test::cat14_30_policy_parser`。


## 2026-11-07 任务31：触发器能力拒绝入口

复用既有有界PG lexer，在native解析/元数据副作用前拒绝CREATE [OR REPLACE] [CONSTRAINT] TRIGGER、ALTER/DROP TRIGGER及ALTER TABLE ENABLE [ALWAYS|REPLICA]/DISABLE TRIGGER，SQLSTATE 0A000。ALTER TABLE沿已有RLS扫描器跳过ONLY/IF EXISTS/限定引号关系名/继承星号，并识别顶层复合action，避免先执行前序ADD COLUMN。普通表/列名、字符串、注释和GRANT TRIGGER保持现有分派。错误不包含输入SQL、函数体或选项值。此接线仅拒绝未支持能力，不创建触发器执行/身份子系统。

独立词法边界`pg_session_test::cat14_31_trigger_parser`；真实非root服务、目录与无副作用回归`pg_catalog_test::cat14_31`。

## namespace 事务门禁

`check_session_transaction_command` 根据已解析的 `SchemaUtility` 类别，仅放行有会话 KV 接线的 Create、CreateOwned、Privileges、Usage、RevokeAll；仍先经过失败事务的 25P02 检查。简单协议和扩展协议 Parse/Execute 都调用该检查，协议 completion tag 继续使用 `command()`。表、函数、类型等其他 GRANT/REVOKE 不因共享 tag 被放行。

邻近回归发现 VIEW 和 DROP INDEX 在后续适配器实现后已可执行，旧夹具的解析错误断言不再成立。本批将 CREATE VIEW、DROP INDEX 加入原有事务 DDL 拒绝列表；DROP VIEW 已有门禁保留。pg12_transaction_libpq.py 按实际 0A000 拒绝阶段断言，继续验证无隐式提交、无 schema 版本变化、双协议恢复和原生 MySQL 共存。


## PG 活跃事务与锁探针

record_error 进入 E 时撤销 PG XID 锁，保留既有失败块协议和显式回滚状态；删除失败保守保留登记。

## 2026-11-12 目录事实声明入口

两个 AsterSQL 专用显式策略入口为 `ALTER ROLE root SET astersql.bootstrap_policy TO 'administrator'` 和 `ALTER DATABASE <db> SET astersql.legacy_acl_policy TO 'preserve_connect'`。它们分别转发既有 RoleUtility/DatabaseUtility 中的窄声明，不是普通 GUC 存储，也不自动作用于所有原生账户/历史库。仅支持这里列出的策略名和值；身份鉴权在运行层执行。

`ALTER LANGUAGE internal OWNER TO root` 转发现有 SchemaUtility 的显式注册；`COMMENT ON DATABASE <db> IS <string-or-NULL>` 和 `COMMENT ON SCHEMA <schema> IS <string-or-NULL>` 转发同一元数据事务。角色/tablespace 注释和其他 language 能力仍门禁拒绝；显式用户事务内不执行这些元数据管理命令。客户端原始内省 SQL 无改写。

## 持久 SQL 函数 DDL

`SessionQuery::SqlFunction` 为简单查询和扩展协议提供同一条会话命令。CREATE/DROP 使用各自的命令标签及空结果元数据。事务门禁在 worker 发布前拒绝操作，事务错误由既有 ReadyForQuery 和 Sync/ROLLBACK 流程恢复。未限定名称使用当前会话的 search path。
