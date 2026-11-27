# PostgreSQL 共享凭证来源与接入契约

核验基线为 `2940da9213bcbf82a0ddfafac1d0dc633b4a5941`。任务 1 属于批次 1，无前序依赖。以下是该提交上的静态证据，覆盖[路线图第 7 章](../../docs/postgresql-18-core-compatibility-roadmap.md)及[大计划 15](../2026-10-24-postgresql18-后续整体实施/15-安全传输认证与身份交接.md)的凭证接入范围。

**生产 SCRAM 接线门槛未满足。** 已确认共享 native 账号、匹配身份和实际 ACL 消费路径存在。生产启动入口没有启用该 native 夹具模式，也没有 PostgreSQL SCRAM verifier 生产者、读取接口或 proof 成功后的生产身份交接。任务 1 的调查已完成。任务 11、14、20 仍不可验收。

## 账号装载、匹配与共享会话

- `ConcreteSession::execute_create_user` 通过 SQL 事务写入 `mysql.user` 的 User、Host、authentication_string、plugin 等字段，提交后排序并通过 `Handle::merge` 发布账户快照。`execute_drop_user` 删除持久账号及相关授权记录，随后清理并发布缓存。共享运行时的 `runtime_privilege_handle` 按 Domain 取句柄，认证从该句柄的 `Get` 读取快照。 [control.rs](../../pkg/session/runtime/control.rs#L5702) · [runtime.rs](../../pkg/session/runtime.rs#L794) · [cache.rs](../../pkg/privilege/privileges/cache.rs#L1702)
- `ConcreteSession::load_diagnostic_metadata_readers` 通过系统表读回账号与授权，调用 `decodeUserTableRow` 解码后排序并发布。调用方是只读诊断启动和测试。`BootstrapCanonicalDomain` 有引导 root 的独立缓存路径。通用 `Handle::UpdateAll`、`UpdateAllActive`、`Update` 和 `ensureActiveUser` 存在；当前 PG native 适配直接消费已发布快照。这些入口没有证明 CLI 生产认证的账号重载、跨实例刷新或 SCRAM 凭证刷新契约。 [session.rs](../../pkg/session/runtime/session.rs#L1884) · [diagnostic.rs](../../pkg/session/diagnostic.rs#L33) · [cache.rs](../../pkg/privilege/privileges/cache.rs#L1707)
- `MySQLPrivilege::connectionVerification → matchIdentity → baseRecord::hostMatch` 按用户名和实际 peer host 匹配排序后的共享账号，支持字面值、网段及模式。PG 提交对端 IP 文本，缓存匹配这里没有反向 DNS 回退。`UserPrivileges::ConnectionVerification` 返回匹配账号主机，调用侧把它与 peer host 分开交给 `ConcreteSession::SetAuthenticatedIdentity`。后者保留经验证的用户名、实际 host 和匹配 host，并清空显式活动角色。对象权限沿现有角色继承逻辑消费这份身份。 [pg_conn.rs](../../pkg/server/pg_conn.rs#L310) · [cache.rs](../../pkg/privilege/privileges/cache.rs#L947) · [privileges.rs](../../pkg/privilege/privileges/privileges.rs#L523) · [dispatch.rs](../../pkg/session/runtime/dispatch.rs#L980)
- 生产 `createServer` 配置 `SecureUnsupported` 或 `InsecureRootOnly`，再给监听器安装 `ConcreteSessionDriver`。`PgService::negotiate` 开启未选库的 PostgreSQL context，经 `auth_plugin_for_user` 和 `authenticate` 走 native 入口，传空响应、空挑战字段和空 TLS 状态。MySQL 的 `ClientConn::openSessionAndDoAuth` 则提交自身握手响应与挑战。显式选用 `BootstrapRootAndNativeAccounts` 的夹具可经 `VerifyNativeAccount → ConcreteSession::pg_verify_native_account → SetAuthenticatedUser` 把匹配身份交给同一 worker；该模式也保留独立的开发 root 分支。PG 启动源码中关于 non-root 一律失败的注释需要结合当前模式分支理解。 [main.rs](../../cmd/tidb-server/main.rs#L1879) · [pg_conn.rs](../../pkg/server/pg_conn.rs#L294) · [conn.rs](../../pkg/server/conn.rs#L1684) · [server/runtime.rs](../../pkg/server/runtime.rs#L2612)

## 字段与策略

| 待核验事实 | 当前来源与消费者 | 接线结论 |
| --- | --- | --- |
| Salt、迭代次数 | `AuthRequest.salt` 是握手挑战字段；PG native 启动传空值，MySQL 路径传自己的挑战。`decodeUserTableRow` 只加载共享 native 账号字段 | 没有生产 verifier salt 或迭代数字段。下游 server-first 需消费该账号 verifier 配套的一组 salt 与迭代次数 |
| StoredKey、ServerKey | `UserRecord.AuthenticationString` 和 `AdditionalAuthString` 由 native 口令插件消费。`checkPasswordForPlugin` 的 SHA-1 等分支没有 PG verifier 解析。LDAP SCRAM 常量用于 LDAP SASL 机制选择 | 两个键均缺生产来源。下游 proof 校验消费 StoredKey，服务端签名消费 ServerKey。禁止从 native 散列或握手响应转换 |
| 显式锁定、自动锁定和口令过期 | `decodeUserTableRow` 保存 `AccountLocked`、密码有效期和 `UserAttributesInfo.PasswordLocking`。`ConnectionVerification` 拒绝显式锁定并返回 `password_expired`；`VerifyAccountAutoLockInMemory` 是独立入口 | 当前 PG native 适配未调用自动锁检查，worker 的身份交接也未消费过期结果。正式认证需明确这些状态的拒绝策略及实际消费证据 |
| 禁止登录、角色映射和 TLS 策略 | `pg_verify_native_account` 按匹配用户名查询持久角色属性，并在 `can_login=false` 时拒绝。缺角色属性的分支仍可通过 native 校验。`ConnectionVerification` 可检查 `mysql.global_priv` 中的 TLS 事实，PG native 适配传默认会话变量 | 已有部分真实账户事实；仍需证明生产入口以同一匹配身份取得登录资格、有效策略和真实传输状态。目录投影与缺失属性不能作为允许登录的依据 |
| 口令字节和数值策略 | 路线图要求凭证生成方及客户端派生端使用 PG SASLprep，并对非法 UTF-8 或禁止序列回退到原字节；服务端 proof 阶段消费 verifier。路线图记录新凭证建议至少 4096 次 | 当前无 PG 生成方、口令字节规则实现或已生效的迭代上下限。正式接入依赖有证据的最小及最大迭代数、salt 长度边界和计算预算。不会由 client-first 决定 |
| 非 root 夹具 | `pg_role_command` 的 `CREATE ROLE … LOGIN` 委托共享 native 创建入口，`DROP ROLE` 委托共享删除入口；`cat14_07` 使用真实连接区分 LOGIN 与 NOLOGIN 并覆盖清理。显式 host 可沿 native SQL 创建及删除，`cat14_07_authenticated_host_is_preserved` 验证匹配 host 保留 | 这些入口可准备 native 账号和 ACL 夹具。当前没有创建、读取或清理真实 SCRAM 凭证的同源夹具入口 |

字段和策略证据见 [conn.rs](../../pkg/server/conn.rs#L287) · [cache.rs](../../pkg/privilege/privileges/cache.rs#L1921) · [privileges.rs](../../pkg/privilege/privileges/privileges.rs#L454) · [LDAP 机制](../../pkg/privilege/privileges/ldap/const.rs#L20) · [pg_database.rs](../../pkg/session/runtime/pg_database.rs#L812) · [pg_catalog_test.rs](../../pkg/server/pg_catalog_test.rs#L13246) · [runtime_test.rs](../../pkg/server/runtime_test.rs#L1232)。

## 可复用的数据库与对象授权

| 授权 | 当前局部生产接口与实际消费者 | 现有测试入口及引入提交 |
| --- | --- | --- |
| CONNECT | `pg_database_facts` 从持久 Access 和角色事实计算 `PgDatabaseFact.can_connect`。`PgService::negotiate → ConcreteTiDBContext::use_db → ConcreteSession::execute_use_database` 在更新 CurrentDB 前检查 `allow_connections` 和 CONNECT。显式数据库路径可复用。 [pg_database.rs](../../pkg/session/runtime/pg_database.rs#L1548) · [ddl.rs](../../pkg/session/runtime/ddl.rs#L1896) | `pg_catalog_test.rs::cat14_17` · `91628c76eecf9068bb0131b953e7e7ef9f03aa4a` |
| schema USAGE | `pg_namespace_facts` 从持久 namespace ACL 计算 `usage`；`pg_bind_relation` 拒绝无 USAGE 的显式 schema，隐式搜索路径按可用 schema 查找。 [pg_schema.rs](../../pkg/session/runtime/pg_schema.rs#L1353) · [server/runtime.rs](../../pkg/server/runtime.rs#L1266) | `pg_catalog_test.rs::cat14_18` · `6f971a2d2da73553d0f46b3d5d117b7e174e7251` |
| 表 SELECT | `execute_relational_select_rows` 消费 `pg_table_access → pg_table_model_access` 的真实表 ACL，适用时继续检查列 ACL；旧对象路径复用共享 `RequestVerification`。 [query.rs](../../pkg/session/runtime/query.rs#L8414) · [pg_table.rs](../../pkg/session/runtime/pg_table.rs#L1035) | `pg_catalog_test.rs::cat14_19` · `b744d9ac7300efd30e2244fe9d7e38ea927e2d33` |

大计划 14 的三个局部入口可消费，无需等待整个计划。当前启动仅对非空的显式 `database` 参数调用 `use_db`，不能据此证明缺省数据库也经过 CONNECT 门禁。任务 14 仍需任务 13 提供生产身份，并用同一非 root 角色逐项证明撤销及授回的实际行为。现有 `cat14_17`、`cat14_18`、`cat14_19` 源码是夹具及断言入口，本轮没有重跑。

## 下游交接

现有 PG 协商消费者是 [pg_conn.rs](../../pkg/server/pg_conn.rs#L197) 的 `PgService::negotiate`，在基线可追溯到 `cc58b6ea0190be8fc19ff584d7b068fc357d3b77`。现有的 native 适配和同一 worker 的身份交接可在 [server/runtime.rs](../../pkg/server/runtime.rs#L1144)、[pg_database.rs](../../pkg/session/runtime/pg_database.rs#L1787) 追踪，native 适配由 `364874a4f468a61de976c728be656ae5314b8091` 引入，`SetAuthenticatedIdentity` 由 `5d66e1bb51a55bb0a01c6f23d8b1f8edad49e99f` 引入。当前基线没有 SCRAM 字段的实际消费者。

- **任务 11** 依赖共享所有者交付真实 verifier 四字段、同一 user/host 的账户策略和生产读取路径，并提供可创建及清理的非 root SCRAM 夹具。读取与刷新必须保留匹配账号身份。现有 `pg_conn_test.rs::startup_auth_roundtrip`、`startup_protocol_30_roundtrip` 可作为协议测试落点，需补真实来源和缺源拒绝证据。
- **任务 14** 可复用现有 ACL 入口。生产身份交接和真实账号的逐项授权验证仍是验收门槛。
- **任务 20** 依赖任务 11 和 14 的证据，再进行独立 libpq 的 TLS、SCRAM、身份与授权组合验证。准备夹具的管理连接需负责撤销授权、关闭临时连接并清理临时对象和角色。
- **任务 22** 依赖凭证来源明确字节规则，才能验证 UTF-8、SASLprep 及原字节回退。只保留字段存在性、策略与结果，不记录口令、verifier、proof 或密钥值。

## 验证范围

采用 Ready 文档适用范围。运行了 `git rev-parse HEAD`、`~/.rustcodegraph/bin/rustcodegraph status`、`~/.rustcodegraph/bin/rustcodegraph query scram --limit 30` 和 `rg -n 'SCRAM|StoredKey|ServerKey|AuthenticationString|AccountLocked' pkg/privilege pkg/session pkg/server`，并交叉阅读当前 HEAD 的字段、调用链、授权测试和路线图。索引中的 SCRAM 命中来自 LDAP 机制及 native scramble 测试等旁支。以源码消费者和夹具入口的复核确认范围，以 `git diff --check` 和暂存区检查确认格式。仓库当前缺少 Ready 技能文件，按任务说明手工选择检查。未运行 Cargo、Go、数据库、客户端，也未使用构建槽位。没有本轮的 PG 18.6 运行时兼容性、认证耗时或资源预算证据。
