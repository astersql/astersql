# `pkg/session/runtime/mysql_timestamp.rs` 逻辑说明

## 文件定位

位于 `ConcreteSession` 的 MySQL 执行层，连接时间表达式、会话语句时钟与虚拟 TIMESTAMP 列的本地索引。

## 核心职责

把用户写入的墙钟时间解释为会话时区中的时刻，用 UTC 供记录和索引编解码。为普通 UPDATE 提供语句级自动更新时间，并为显式提示的虚拟时间戳索引提供物理键读取。

## 主要符号

- `timestamp_for_storage`、`timestamp_from_storage` 转换 UTC 与会话时区，保留小数秒精度。
- `timestamp_function`、`mysql_unix_timestamp` 为一参数时间函数提供计算入口。
- `apply_mysql_on_update_timestamp` 选择未被显式赋值、声明了 ON UPDATE 的列。
- `relational_hinted_timestamp_index` 在符合条件的单表扫描上承接 USE/FORCE INDEX。
- `check_strict_timestamp_index_update` 检查非唯一虚拟 TIMESTAMP 索引待删除的旧键和待写入的新键。

## 执行流程

INSERT 把显式 TIMESTAMP 值规范成 UTC。UPDATE 从会话覆盖时钟或系统时钟取一次时刻，普通列有变化时按列精度更新。时间生成表达式先读取会话墙上时间，求值后把生成值转换回 UTC；行值和索引键都据此编码。覆盖扫描读取实际索引键，投影按读取会话时区显示。

## 数据与状态

沿用关系行字符串、表列精度、`RuntimeTimeZone` 和现有 UTC 行与索引编码。由此运行时写入的虚拟时间戳携带写入时求得的 UTC 值，旧记录缺少该字段时可从基列按 UTC 补算。语句时钟、检查模式随会话隔离。

## 依赖与调用关系

依赖现有 Time 解析及 chrono 时区转换。`control` 负责 SET，`dml` 维护行和索引，`relational_scan` 提供索引迭代与解码，`system_session` 的回填沿用同一虚拟字段读取逻辑。

## 错误处理与边界

非法墙钟时间在写路径报错。带参数的 UNIX_TIMESTAMP 通过 SET 路径返回十进制 Unix 秒。覆盖扫描要求所读列与残余条件都可从索引获得，完整索引范围扫描在应用残余谓词前保留所有候选，LIMIT 在筛选后执行。

## 并发与资源生命周期

每条普通 UPDATE 只获得一次语句时间。STRICT 的旧索引键检查使用现有事务读取路径；索引变更仍经原有行锁与提交路径按记录写入。物理索引扫描沿用关系扫描的快照及迭代器关闭规则。

## 与 Go 版本的对应关系

承接 `TestIssue66753` 的带精度时钟、UTC 和 UTC−8 两次更新、索引重建、物理键读取及索引一致性检查。完整的 Go 时间表达式、索引提示和事务断言矩阵由对应组件继续承接。

## 扩展指南

增加时间函数或索引访问形态时，沿用已有 AST、列类型和 UTC 存取边界。验证应同时观察记录值和索引值，并保留小数秒及不同会话时区的断言。
