# `pkg/session/diagnostic_sql.rs`

## 文件定位

诊断模式的客户端 SQL 白名单，由会话调度在执行前调用。

## 核心职责

检查系统表 SELECT/集合查询、USE、列入白名单的元数据 SHOW、非 ANALYZE 的 EXPLAIN SELECT/集合查询，以及 `RECOMMEND INDEX RETURN RESULT FOR`。递归遍历 AST，排除写入、锁、文件输出、变量赋值和有副作用的函数。直接 SELECT 还通过当前库和视图回调验证表来源。

## 主要符号

- `is_diagnostic_sql_allowed(statement, current_database, is_view) -> bool`：crate 内入口；回调 `Fn(&str, &str) -> bool` 判断表是否视图。
- `diagnostic_recommend_index_allowed` 检查推荐动作，解析完整的内嵌 SQL，并逐条调用 `diagnostic_recommend_index_query_allowed`。
- `DiagnosticSqlChecker<F>` 保存拒绝标志、表来源限制、子查询许可、当前库、CTE 作用域栈及视图回调。
- `ast::Visitor` 实现：普通节点负责 SELECT 限制和 scope，embedded 节点负责 CTE/hint/表达式，table-name 钩子负责库与视图限制。
- `diagnostic_side_effect_function` 与 `diagnostic_read_only_show_type`：显式匹配拒绝函数和允许 SHOW 种类；未知 SHOW 默认拒绝。

## 执行流程

直接 SELECT/SetOprStmt 使用 system-table 模式遍历，必须 `!denied && has_table`。USE 直接通过。SHOW 先检查类型 allowlist，再以非 system-table 模式遍历。EXPLAIN 拒绝 analyze、无子语句，以及 SELECT 和集合查询以外的子语句，再以非 system-table 模式遍历。

索引推荐只允许 `RETURN RESULT`。SQL 字符串完全为空时通过。非空字符串必须完整解析出至少一条语句，且每条都必须是 SELECT 或 SELECT 集合查询，解析失败时整批拒绝。推荐查询可以引用普通表和包含表达式子查询，检查器继续深入子查询检查锁及副作用。

各路径仍检查 SELECT 子块的语句类别、锁、文件输出和 `SET_VAR`，还拒绝变量赋值和有副作用的函数。EXPLAIN 继续拒绝表达式子查询。检查器通过 AST 的 CTE 遍历钩子进入 CTE 定义。

## 数据与状态

当前数据库按 ASCII 小写保存。直接查询的表名若不带 schema，先从内到外匹配 CTE 名；命中则不视为实体表。否则采用显式 schema 或当前数据库，必须满足 metadef 的 IsMemDB 或 IsSystemDB，置 has_table，并通过 is_view 回调拒绝视图。系统库视图可能访问普通表，因此不能凭 schema 放行。

SELECT、集合语句和集合列表进入/离开时 push/pop scope。递归 CTE 在进入定义时可见自身，非递归 CTE 在定义离开后才可见。CTE 引用本身不置 has_table，因此纯常量 CTE 不能绕过实际系统表要求。EXPLAIN/SHOW 不检查表库和视图，也不要求 has_table；所以 `EXPLAIN SELECT 1` 和普通表 join 可通过。

## 依赖与调用关系

入口依赖 `astersql_parser_ast` 的 Node/Visitor/ExprKind、`astersql_parser` 的默认 SQL 解析器和 `astersql_meta_metadef` 的库分类。`runtime/dispatch.rs` 在诊断模式下执行每条客户端语句前调用入口。当前数据库来自会话，视图回调读取 Domain InfoSchema。拒绝时返回 `runtime_read_only_mode_error`。

内部 restricted SQL 在会话调用边界绕过。prepared statement 由另一条会话边界检查。会话对外层 SQL 批次逐条调用白名单，单条推荐语句的内嵌 SQL 则在白名单内整批检查。

## 错误处理与边界

白名单返回布尔值。内嵌 SQL 的解析错误直接映射为整批拒绝。外层 SQL 的解析错误及后续执行错误由会话返回。

拒绝函数精确为 `get_lock`、`release_lock`、`release_all_locks`、`last_insert_id`、`nextval`、`lastval`、`setval`、`sleep`、`setvar`；不按参数区分。SHOW 类型显式包括数据库/表/列/状态/变量、各 Create 元数据、Grants、MaskingPolicies、Triggers、过程/函数状态、索引、ProcessList、OpenTables、Events、Plugins、Privileges、Errors、Warnings、Charsets/Collations、Engines、Builtins 和复制状态等，完整集合以源码 matches 为准；Profile 和 TableRegions 不在允许面。

## 并发与资源生命周期

每次调用独占一个 checker，scope 与集合随调用销毁，没有全局缓存、锁或后台任务；回调的元数据一致性由调用方负责。本文件没有取消参数或事务，不负责阻止所有潜在 I/O；递归 AST 检查与实际执行能力、安全性必须分别验证。

## 与 Go 版本的对应关系

Go 用 ast.Walk、MetaOnlyInfoSchema 与 map。Rust 用 accept/Visitor、embedded hooks 和注入的 is_view 闭包。两端在白名单中完整解析推荐查询，并检查每个 SELECT 子块。Go 通过 fix-control `43817` 禁止优化期间求值非相关子查询，`RETURN RESULT` 通过结果集返回建议且不持久化。Rust 的会话已接入白名单，仍缺少索引顾问执行接线和 `43817` 的规划保护。通过白名单的推荐语句当前会在 SQL 分发阶段报错。

## 扩展指南

调整白名单时同步核对 Go 和 Rust 的 AST 检查，覆盖嵌套子查询、CTE、`SET_VAR`、视图和当前库。接入推荐执行器时验证建议列、只返回结果的动作语义，以及读取结果集时 `43817` 对非相关子查询求值的保护。
