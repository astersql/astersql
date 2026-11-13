# `pkg/server/pg_result.rs` 逻辑说明

## 文件定位

`encode_formats` 先在内存中完成整个响应的校验和编码，再依次产生 `T`（RowDescription）、`D`（DataRow）和 `C`（CommandComplete）；`write_result` 仅负责把已编码消息交给 socket 写层。

## 核心职责

1. `adapt_session_query`/`adapt_query` 在 PostgreSQL 会话边界适配两类兼容查询：启动时间探测，以及投影位置上的 `current_catalog`。适配依赖词法边界或 AST 字段偏移，不做全局字符串替换。
2. `command` 在执行前解析完整 SQL，只接受单条、可映射到 PostgreSQL完成标签的语句；空输入返回 `None`，多语句、`REPLACE` 和未列出的语句返回 SQLSTATE 与消息。
3. `CatalogColumnType` 与 `pg_type` 把引擎原生类型和目录提供者的专用类型码映射为 PostgreSQL OID/定长宽度。映射只看元数据，禁止根据单元格内容猜类型。
4. `value_text`、`value_binary`、`binary_array` 和 `bytea` 将 `Value` 编为文本或大端二进制字段，同时拒绝 PostgreSQL 无法无损表达的引擎值。
5. `encode_formats` 先在内存中完成整个响应的校验和编码，再依次产生 `T`（RowDescription）、`D`（DataRow）和 `C`（CommandComplete）；`write_result` 仅负责把已编码消息交给 socket 写层。

## 主要符号

- `adapt_session_query(sql, startup_epoch_micros)`：先调用内部 `startup_time_query` 识别 `round(extract(epoch from pg_postmaster_start_time() at time zone 'UTC'))`，命中时以服务启动微秒时间生成十进制常量，再交给 `adapt_query`；未命中时直接返回借用或改写后的 SQL。
- `startup_time_query`：使用嵌套 `token` 逐 token、大小写不敏感匹配，并检查标识符边界。它保留别名或尾随内容给规范解析器验证；无后缀或只有分号时补 `AS round`。正数微秒按 PostgreSQL `ROUND(numeric)` 的半数远离零规则取整。
- `adapt_query`：仅在输入含大小写不敏感的 `current_catalog` 候选时解析 AST。`CatalogProjection` 只改写无 schema/table 限定、且确实位于 `SelectStmt.Fields` 投影中的同名列；无显式别名时写为 `CURRENT_DATABASE() AS current_catalog`，已有别名时仅写为 `CURRENT_DATABASE()`。结果保留 PostgreSQL name 类型。
- `command`：返回 `Option<&'static str>` 完成标签。支持 SELECT/集合查询、INSERT、UPDATE、DELETE、常用 DDL、BEGIN/COMMIT/ROLLBACK 和 SET；语法错误为 `42601`，不支持的协议语义为 `0A000`。
- `CatalogColumnType`：为 PG 目录提供者保留 230..=241 的 crate 内类型码，覆盖内部 `"char"`、OID/regclass、数组、vector、bpchar 和 aclitem[]。`from_code` 恢复枚举，`wire_type` 给出 PostgreSQL OID 与 `typlen`。
- `pg_type`：优先读取 `NativeType`，后备才读 `ColumnInfo`。布尔标志优先；整数按有符号性扩宽，`uint64` 映射 numeric，二进制 charset 映射 bytea，字符串映射 text，时间映射无时区 date/time/timestamp；未知类型报错。
- `value_text`：NULL 返回 `None`；数值和浮点生成 PostgreSQL 文本形式；bytea 输出 `\\x` 十六进制；布尔归一化为 `t`/`f`；零日期、非法日期、超过 23 小时的 MySQL TIME、NUL 文本均被拒绝。
- `value_binary`：生成 PostgreSQL 网络字节序的 bool、整数、OID、浮点、日期、时间、timestamp 和目录数组/vector。日期/时间以 PostgreSQL 2000-01-01 epoch 编码，保持引擎微秒精度。
- `binary_array`：解析受控的一维目录数组或空白分隔 vector，支持引号、反斜杠转义和未加引号的 `NULL`；生成维数、null 标志、元素 OID、长度/下界及逐元素长度。嵌套数组和畸形分隔符被拒绝。
- `encode`：文本格式快捷入口，相当于 `encode_formats(result, command, &[])`。
- `encode_formats`：核心纯编码函数；校验格式码、列/原生类型/行宽一致性，构建元数据和各行，最后根据命令与影响行数生成完成标签。
- `write_result`：遍历 `encode` 的结果，通过 `pg_conn::write_message` 写 socket。由于先调用 `encode`，值或元数据错误不会留下半个 RowDescription/DataRow 流。

文件没有 trait、全局可变状态或条件编译项；公开面均为 `pub(crate)`，其余辅助函数为模块私有。

## 执行流程

简单查询主链见 `pkg/server/pg_conn.rs`：收到 `Q` 后，连接层先尝试 `SessionQuery` 与目录查询；普通 SQL 再依次经过 `pg_name::adapt`、`adapt_session_query` 和 `command`。`command` 返回 `None` 时写 EmptyQueryResponse（`I`）；返回标签时调用规范会话执行，单一 `QueryResult` 交给 `write_result`。多结果由连接层单独拒绝。

扩展协议主链见 `pkg/server/pg_extended.rs`：Parse 阶段对普通语句调用 `adapt_session_query` 与 `command`，保存命令标签和 prepare 元数据；Describe 用 `description_formats` 构造空行 `QueryResult` 并调用 `encode_formats` 取得 RowDescription；Execute 用 portal 的逐列格式码再次调用 `encode_formats`，并核对执行期 RowDescription 与 Describe 缓存完全一致。

编码内部顺序如下：先验证格式数组；若有列，验证 `native_types.len() == columns.len()` 并一次性计算全部 `(oid, typlen)`；生成列名、未知来源表/属性、OID、长度、typmod=-1、格式码；逐行验证宽度并按格式调用 `value_text` 或 `value_binary`；无列时不产生 `T`/`D`；最后始终产生 `C`。SELECT 的标签含返回行数，INSERT 为 `INSERT 0 <affected_rows>`，UPDATE/DELETE 含影响行数，其余原样使用命令标签。

## 数据与状态

核心输入是拥有所有权的 `QueryResult`：`columns` 给出协议可见列名和 MySQL 风格后备类型，`native_types` 保存未被 MySQL wire 截断的原始类型，`rows` 保存 `Value`，`state.affected_rows` 参与完成标签。`pg_type` 的设计不变量是元数据决定 OID，NULL 或某一行的实际值不能改变列类型；`pkg/server/pg_types_test.rs::missing_original_metadata_is_explicitly_unsupported` 验证缺失原生元数据会显式失败。

`CatalogColumnType` 的私有编号在 PG 目录提供者与本编码器之间流通。`pkg/server/pg_catalog.rs` 为目录列选择编号，`pg_result.rs` 再映射到真实 PostgreSQL OID。`regproc` 使用内部编号 217，对外仍为 OID 24。原生 DECIMAL 的编号 246 保留给 PostgreSQL numeric 1700。

输出 `Vec<(u8, Vec<u8>)>` 完全拥有消息体。`encode_formats` 不缓存、不修改输入，也不读 `response_lifecycle`/`result_set`；生命周期完成和写耗时由 `pg_conn.rs`、`pg_extended.rs` 的调用层处理。

## 依赖与调用关系

直接上游：

- `pkg/server/pg_conn.rs` 调用 `adapt_session_query`、`command`、`write_result`，构成简单查询路径。
- `pkg/server/pg_extended.rs` 调用 `adapt_session_query`、`command`、`encode_formats`，构成 Parse/Describe/Execute 路径。
- `pkg/server/pg_catalog.rs`、`pkg/server/pg_oid.rs` 使用 `CatalogColumnType` 为目录结果携带专用类型信息。
- 测试 `pg_query_test.rs`、`pg_types_test.rs`、`pg_extended_test.rs`、`pg_datagrip_test.rs` 直接调用编码或类型枚举。

直接下游：

- `astersql_parser::New().ParseSQL` 与 `astersql_parser_ast::Visitor` 提供规范解析和安全 AST 改写。
- `astersql_parser_mysql::type::{IsBooleanFlag, UnsignedFlag}` 解释引擎类型标志。
- `chrono::{NaiveDate, NaiveTime, NaiveDateTime, Timelike}` 实现 PostgreSQL 二进制时间 epoch/精度转换。
- `pkg/server/conn.rs` 提供协议无关结果桥，`pkg/server/pg_conn.rs::write_message` 添加 tag 与四字节长度并写 socket。

RustCodeGraph 对 `encode_formats` 的 callee 边确认了本文件的 `invalid`、`count`、`length`、`pg_type`、`value_text`、`value_binary`。索引对部分 crate 内 caller 未返回边，因此上游调用由精确引用搜索和上述调用文件源码补证。

## 错误处理与边界

SQL 适配/门禁使用 `Result<_, (&'static str, String)>`，让调用层直接形成 PostgreSQL SQLSTATE。解析错误映射为 `42601`；多语句、REPLACE、空 prepared statement或不支持命令等协议能力限制使用 `0A000`（其中部分由调用层产生）。改写只触及 AST 已确认的投影字段，字符串、注释、相似标识符、限定列与别名均保持。

编码错误统一为 `io::ErrorKind::InvalidData`，包括字段数超过 i16、字段长度超过 i32、格式码不是 0/1、格式数与列数不一致、原生元数据数不一致、行宽错误、列名/NUL 文本、未知类型、非法布尔或数值、无法表达的 MySQL 时间、畸形数组及精度/范围溢出。socket 写失败则保留底层 `io::Error`。

边界策略是“拒绝而非悄悄改变”：无符号 smallint/int 会提升到更宽 PG 整数，uint64 提升为 numeric；MySQL 零日期和 duration TIME 不强转；二进制 `Value::Bytes` 只有元数据为 bytea 才可编码；JSON 等未支持类型即使值为 NULL 也不会伪装为其他类型。`encode_formats` 在返回任何消息前构建并验证完整向量，但 `write_result` 开始写后若 socket 中途失败，已写网络字节无法回滚。

## 并发与资源生命周期

本文件自身无锁、线程、异步任务、通道或共享可变状态；所有函数除 `write_result` 外均为同步纯计算。`adapt_session_query` 接收由 `PgService` 启动时固定的 `startup_epoch_micros`，因此不同连接对启动时间探测得到一致值，但本文件不拥有该状态。

`write_result` 借用当前连接的 `TcpStream` 并顺序写消息；它不关闭、克隆或保存 socket。`QueryResult` 和编码缓冲仅在调用栈内存在。扩展协议把编码后的消息保存在 portal 中以支持分批 Execute，缓存归 `pg_extended.rs` 管理；响应 lifecycle 的 `finish` 也由调用者在编码/写入后执行，不属于本文件职责。

资源风险主要是内存放大：整个结果先复制到消息向量，文本/bytea/数组还会产生中间 `String`/`Vec`。这换取了编码失败前不发送部分元数据的协议一致性。新增无界类型或超大目录数组时应评估该峰值，而不是绕过 `length` 检查直接流式写入。

## 与 Go 版本的对应关系

可对齐的共享语义来自 Rust `pkg/server/conn.rs` 对 Go server/session 结果的移植：`QueryResult`、`ColumnInfo`、`Value` 和 `SessionState.affected_rows` 仍承载规范执行结果；本文件只做 PG 表达。它刻意不改变 MySQL fallback，例如 `pg_types_test.rs::native_metadata_bridge_preserves_boolean_and_mysql_columns` 证明布尔差异保存在 `NativeType` 标志，而共享 MySQL 列和值保持不变。

因此后续 Go/Rust 对齐时，应把本文件视为协议适配层：执行、事务和影响行数必须继续来自共享引擎；不能为了 PostgreSQL 兼容在此实现第二套 SQL 语义，也不能把目录专用 230..=241 类型码泄漏到 Go/MySQL 路径。

## 扩展指南

- 新增普通 SQL 命令：先确认规范 parser AST 类型，再扩展 `command` 的标签映射，并在 `pg_query_test.rs` 添加支持/拒绝和多语句边界。若完成标签需要行数或 OID，需同步 `encode_formats` 的 completion 分支。
- 新增引擎类型：在 `pg_type` 添加基于 `NativeType` 的稳定 OID 映射，同时实现 `value_text` 和（若允许 binary portal）`value_binary`；在 `pg_types_test.rs` 同时验证 OID、文本值、二进制值、NULL、上下界和错误输入。不要根据首行值推断类型。
- 新增目录类型：只在 `CatalogColumnType::{from_code, wire_type}` 与 `pg_catalog.rs` 提供者之间分配不冲突的内部码；数组/vector 还需更新 `binary_array` 的元素 OID，并扩展 `pg_extended_test.rs` 的 Describe/Execute 与 array wire assertions。
- 新增查询适配：优先使用 AST 节点及源码 offset；若是 parser 前的特殊探测，必须像 `startup_time_query` 一样逐 token 验证边界，并在 `pg_query_test.rs` 覆盖字符串、注释、相似标识符、大小写、空白和尾随语句。
- 改动编码顺序或流式输出：必须保留“编码错误不会先发送 RowDescription”的不变量，并验证 socket 写失败、portal 重放和 response lifecycle。性能优化应先测量整结果缓冲的峰值，再设计有等价原子性的分段方案。
- PostgreSQL binary 时间与数组格式涉及 epoch、网络序、维度下界和 NULL 标志，兼容风险高；应使用真实客户端集成面 `pg_client_integration_test.rs` 或现有 `pg_extended_test.rs` 补回归，而不是把测试嵌入生产文件。

## 连接方言身份

adapt_query 与 command 对 PG 请求的前置解析显式使用 Parser::with_dialect(PostgreSQL)，避免普通查询到共享内核之前丢失方言身份。结果 OID/编码逻辑未改变。

## PostgreSQL numeric 声明与舍入

OID1700的RowDescription由NativeType.length/decimal编码((p<<16)|(s&0x7ff))+4；裸numeric仍为-1，NULL和空结果使用同一元数据。

## 无符号桥接（任务13）

U64 来源 code=8 + UnsignedFlag 提升为无约束 numeric；其 MySQL 显示宽度和 decimal 不生成 PG numeric typmod。只有原生 DECIMAL/NEWDECIMAL（code 0/246）声明可编码 numeric 精度与 scale。独立 TCP 回归 pg_scalar_13 覆盖五种 unsigned 来源域的端点、NULL、Describe 和零行描述。

## PostgreSQL 任务18：浮点宽度与文本

按既有OID700/701格式化Float及Text两种值载体；在binary32/binary64宽度上生成最短可往返小数，并按PG指数阈值和带符号至少两位的指数拼写输出。用小整数系数的2/5因子比较排除二进制舍入中点；保留NaN、无穷、负零及NULL。共享MySQL结果编码不调用该函数。命令分类入口保留精度错误22023，避免在共享会话之前将其覆盖为42601。

## 2026-10-26 文本族身份边界（任务21）

结果 OID 优先使用共享内核文本身份，varchar/bpchar 的 typmod 来自声明长度；无长度为 -1，NULL及零行沿用固定元数据。

任务27：`bytea_escape(&[u8])` 提供会话 bytea_output 工作流可复用的纯字节 escape 编码（可打印 ASCII 直出、反斜杠双写、其他字节三位八进制）。默认结果仍沿 `bytea` 小写 hex；本任务不接线会话设置。独立 pg_types_test 覆盖全部256字节及空序列。

## UUID显式转换局部接线

UUID内部类型描述为OID2950、typlen16、typmod=-1，简单查询文本出口使用PgUuid规范输出；不按首行或显示文本决定身份。

## UUID结果二进制输出与稳定描述（任务4）

`value_binary` 的 OID2950 分支复用 `PgUuid` 解析规范载体，以 `as_bytes()` 按文本字节顺序输出原16字节，不交换字节、不限制version/variant。文本出口仍为36字节小写规范UUID；NULL沿公共分支输出长度-1。`pg_type` 保持2950/16，typmod=-1；statement Describe格式0，portal按Bind选择格式，Execute不再发送描述。

独立 `pg_types_test::pg05_uuid_output_*` 覆盖260组字节样本、首行/全NULL、零行、原生身份缺失及非法内部载荷的发送前原子拒绝。`pg_extended_test::pg05_uuid_output_portal_formats_rebinding_and_empty_rows` 使用真实共享会话与TCP，验证两portal混合格式、重绑定、空集、重复Execute及Close清理。共享整结果预编码不变，不新增状态或外部依赖。真实18.6客户端四方向差分由后续任务5验收，此处不宣称其通过。

## JSON显式转换与类型交接

TypePgJson在简单查询描述为114/-1；typmod沿未声明值-1。两格式原文输出与校验见下节。

## JSON结果原文与稳定描述（任务9）

`value_text`对OID114只接受SQL NULL或原文Text载体，复用`PgJson::from_bytes`验证完整文档及编码，保留空白、重复键、Unicode转义及精确数字的词法。非法内部载荷、数值/bytes外观不冒充规范json。`value_binary`对114直接输出同一原文字节，不添加jsonb版本前缀。NULL长度-1、JSON null长度4、字符串"null"长度6。

`pg_type`既有TypePgJson映射114/-1及typmod=-1不变，描述不依赖行值。独立`pg05_json_output_*`断言覆盖20组原文、首行/全NULL和零行的两种结果格式、非法载荷/缺原始身份的发送前拒绝，以及真实TCP statement/portal Describe、两portal混合格式、重绑定、重复Execute与Close。完整TCP运行证据及环境限制记录于本次编号任务，不将测试注册或编译当通过。


## 2026-10-27 JSONB显式转换接线

TypePgJsonb描述为3802/-1/-1，简单查询输出共享执行器已规范化文本；结果两格式codec见任务15。


## JSONB结果与空值描述（任务15）

`value_text`对OID3802仅接受SQL NULL或Text载体，复用`PgJsonb::from_bytes`严格校验并输出规范JSON；对象键按UTF-8字节长度和内容排序，重复键保留最后值，精确numeric及输出scale沿既有规范值保留。非法JSON、超域数值、非法Unicode及非Text载体均在发送前拒绝。`value_binary`对3802输出单字节01加同一规范文本，不发送MySQL BinaryJSON布局。

`pg_type`既有3802/-1及typmod=-1无需修改；SQL NULL沿公共DataRow长度-1，JSON null为text的四字节null或binary的01加null。独立`pg05_jsonb_output_*`测试覆盖规范值、精确数字、Unicode、首行/全NULL、空集、缺身份及非法内部值原子拒绝；真实共享会话TCP覆盖statement/portal Describe、两portal混合格式、重绑定、重复Execute与Close。任务16另行验收精确PostgreSQL18.6/libpq四方向差分，本任务测试不代替该证据。


## int4 数组共享求值与协议

普通1007结果的 text/binary 输出均经规范 PgArray：text验证并规范化完整维度/下界文本，binary使用 to_binary 保存 shape/lower/元素NULL；不再进入目录数组固定下界/字符串拆分编码。RowDescription沿既有 NativeType 数组身份固定1007/-1/-1，SQL NULL保留外层-1。

## 2026-10-27 数组显式转换（任务23）

OID1016转换结果通过规范PgArray与pg_cast_int8解析后输出文本或binary，元素20/8字节、维度/下界/NULL保真；不增加1016 Bind解码或参数白名单。


## text 数组逐族接入（任务25）

普通text[]结果OID1009使用与Bind相同的规范PgArray解析及to_text/to_binary，保留显式下界、Unicode、空串和NULL字样引用；不再走目录专用字符串数组编码器。结果元数据仍1009/-1/-1。


## bool 数组逐族接入（任务26）

OID1000结果与int4/text数组使用同一规范PgArray，元素Bool编码为text t/f或binary00/01，避免旧目录字符串数组路径丢失下界；RowDescription保持1000/-1/-1。

## 2026-10-27 int2数组局部接线

OID1005文本/二进制结果沿规范PgArray，保留形状、下界和两层NULL。

行为与验证见 `docs/postgresql-pg05-array-int2-evidence.md`；不开放完整跨族cast、存储或数组运算。


## 2026-10-27 int8数组局部接线

Int8数组结果改走与Bind相同的array_text及标量codec，删除仅显式转换结果使用的重复int8解析；OID1016/-1/-1及8字节网络序沿既有出口。

行为与验证见 `docs/postgresql-pg05-array-int8-evidence.md`；不新增完整跨族cast、存储或数组运算。


## 任务29 bytea数组局部接线

普通Bytea数组结果OID1001沿共享canonical text/binary输出，标量bytea hex输出转调types下层同一函数；statement/portal身份不随首行、NULL或格式改变。


## numeric数组开放（任务30）

numeric binary输出改为共享PgNumeric codec；OID1231进入规范数组输出，RowDescription保留numeric数组元素typmod。

当前精确18.6差分与验证记录见 `docs/postgresql-pg05-array-numeric-evidence.md`；只承诺记录范围。


## float4数组与原始binary32位型（任务31）

OID700与1021的内部Value::Bytes载体直接按原始位型编码binary；text出口使用共享float4_text/PgArray::to_text，NaN文本规范为NaN但binary保留sign/payload/signalling。既有finite float_text算法提取到types供标量/数组共用，无算法复制。

验证与兼容性范围见 `docs/postgresql-pg05-array-float4-evidence.md`；测试位于对应独立测试文件，生产文件不嵌入单元测试。


## float8数组与binary64位型（任务32）

OID701/1022的已定型Bytes结果直接发binary，text结果调用共享codec；身份、shape/lower/NULL不经文本往返丢失。

行为证据与本机验证限制见 `docs/postgresql-pg05-array-float8-evidence.md`；测试保持在同目录独立测试文件。

## 2026-10-28 varchar数组局部接线

普通结果1015使用规范数组text/binary输出和n+4 typmod；无行/NULL仍由NativeType保留类型。独立测试见同目录既有测试文件及server的pg05_array_varchar前缀；真实18.6证据见`docs/postgresql-pg05-array-varchar-evidence.md`。

## 2026-10-28 bpchar数组局部接线

本文件在既有数组消费者中注册Bpchar元素1042/数组1014身份，保留字符长度typmod、shape/lower及两层NULL。标量转换复用pg_text_cast，按字符截断并补U+0020，不复制标量实现。独立测试见对应测试文件的pg05_array_bpchar前缀；18.6差分及限制见`docs/postgresql-pg05-array-bpchar-evidence.md`。


## date数组逐族接入（任务35）

1182文本/二进制结果复用规范PgArray及1082标量codec，OID/typlen/typmod为1182/-1/-1，BC空格沿共享容器引用。独立pg05_array_date测试及18.6差分证据见docs/postgresql-pg05-array-date-evidence.md。


## 任务36：time数组

注册1183文本/二进制结果，OID1183/typlen-1及time precision metadata保持；规范元素字节由共享PgArray输出。 独立pg05_array_time测试与18.6差分见docs/postgresql-pg05-array-time-evidence.md。

## timestamp数组接线（任务37）

1115沿规范数组文本/二进制结果消费者输出，RowDescription保持-1 typlen及p=0..6 typmod。 独立行为与18.6差分证据见 `docs/postgresql-pg05-array-timestamp-evidence.md`。


## 2026-10-28 timestamptz数组（任务38）

1185结果保留precision描述，文本验证瞬时后保留会话显示偏移，binary通过规范数组标量codec输出UTC字节。 验证见 `docs/postgresql-pg05-array-timestamptz-evidence.md`；跨族转换、数组运算及持久化不在本任务范围。

## 任务39：interval数组必要接线

Interval数组Describe为1187/-1并使用标量同规则编码fields/p；binary直接经元素codec保留三分量，text在Execute取IntervalStyle格式化元素。结果含本族时读取设置，其他族沿原出口。

## UUID 数组接线（任务40）

普通Uuid数组结果进入规范数组codec，输出2951/-1/-1及portal选择格式；binary头2950、元素16字节原序。


## PostgreSQL json 数组（任务41）

注册元素114/数组199，复用PgJson保留原文；此文件承担规范载体、类型身份或既有消费者分派的局部接线，不扩展标量算法。独立pg05_array_json测试及18.6四方向差分见docs/postgresql-pg05-array-json-evidence.md。


## PostgreSQL jsonb 数组（任务42）

JSONB[]结果允许3807，text/binary沿规范PgArray，binary头元素3802及每元素01前缀。 独立pg05_array_jsonb测试和18.6四方向原始证据见docs/postgresql-pg05-array-jsonb-evidence.md。

### 无目标 DO NOTHING 门禁

supported_conflict_do_nothing 同时接受无目标 Any 和无谓词的非空列推断 DO NOTHING。命名约束、谓词目标及 DO UPDATE 保留门禁；无目标返回行与计数继续来自共享执行结果。


## 2026-11-02 命名约束仲裁

命名约束 DO NOTHING 通过相同协议执行能力检查，保留原冲突 AST 给共享会话验证身份；DO UPDATE 和谓词目标继续使用既有门禁。

普通 CREATE INDEX 的协议命令分类复用现有共享 DDL 执行并返回 CREATE INDEX 标签，用于原验收中创建不能冒充约束的独立唯一索引；不新增索引存储算法。

supported_conflict_do_nothing 验证全部 Elements 均为无表达式、无长度/排序的基本列；表达式与混合推断保持0A000写前门禁。准备阶段保留冲突AST和原SQL，描述用analysis_sql不成为执行SQL。

PG10-10：结构化 PostgreSQLCapabilityError 映射为0A000；普通解析错误维持42601，不通过错误文本猜测合法性。

## 2026-11-02 冲突更新候选行绑定

共享 INSERT 支持无动作 WHERE 的基本唯一目标 DO UPDATE：旧行与默认值求值后的 excluded 分别绑定，SET 右侧同时读取旧行；保留未赋值列，按实际新行投影 RETURNING 并按 PG 计数。supported_conflict_action 同时用于简单和扩展执行门禁，扩展 prepared handle 保留原始冲突节点。目标谓词、动作 WHERE、重复命中、生成列及物化视图日志表仍保留独立能力门禁。测试入口为 pg10_11_behavior 和共享层 pg10_11_；运行证据见本次交接。


## 2026-11-02 冲突更新动作条件

PG10-12：动作 WHERE 在共享冲突路径按旧行与 excluded 绑定，受限 `<` 比较和布尔字面量/转换复用共享表达式求值；仅 TRUE 更新，FALSE/NULL 不求值 SET、不返回旧行且不计数。不变值更新仍计1，目标 WHERE 与部分索引推断继续拒绝。扩展协议保留支持的冲突子句参数映射，typed NULL 和新 Bind 条件值进入同一执行链。测试入口 pg10_12_behavior、pg10_12_action_condition；独立参考端、真实并发与性能不在本次验收范围。

## 索引生命周期命令标签（2026-11-05）

独立索引改名适配为单一RenameIndex动作时输出ALTER INDEX；DropIndexStmt输出DROP INDEX。pg13_014_differential使用独立libpq核对成功标签、SQLSTATE及恢复状态。

CatalogColumnType::PgNodeTree 将目录表达式/谓词的描述映射为 pg_node_tree/194、长度-1；普通无表达式值为NULL，不冒充 text/25。


## 2026-11-06 数据库授权事实与查询

PG18 aclitem没有typsend。NULL aclitem[]在binary模式仍为NULL；非NULL（包括显式空数组）以带源PgFunctionError拒绝42883，不把ACL字符串当二进制数组。encoding_sqlstate保留该源SQLSTATE。

聚焦行为回归：`pg_catalog_test::cat14_17`。


## namespace 事务版本（PG 身份批次 4）

`CatalogColumnType::Xid`（内部 code 216）独立于 OID，描述为 PostgreSQL xid/OID 28、长度 4、typmod -1。有界整数载体以无符号十进制文本或四字节大端二进制编码；负数和大于 u32::MAX 的值在写出响应前拒绝。pg_namespace 的 xmin 使用系统属性 -2，编码器允许其已注册系统来源，其余非法负属性仍拒绝。

## 目录 varchar[] 身份

`CatalogColumnType::VarcharArray` 使用私有码221，经 `from_code` / `wire_type` 声明1015、变长-1。无长度cast的typmod由目录提供者的native length=-1保留；文本与二进制仍使用既有数组编码器。`binary_array` 对1015使用元素OID1043，包括零维空数组头，不因空值改成text[]。真实服务回归见 `pg_datagrip_test::cat60_descriptions`。
