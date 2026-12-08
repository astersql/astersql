# task_handler.rs

## 文件定位

`pkg/mvservice/task_handler.rs` 是物化视图调度器与数据库任务实现之间的接口边界，对应 Go 提交 `4f84350e6629967772323969c95ce2686c092e69` 的 `task_handler.go`。

## 核心职责

抽象刷新、日志清理、日志统计分析、手动取消退避持久化和元数据加载，并统一识别“用户手动取消”错误；`SessionPool` 抽象具体处理器需要的会话资源。

## 主要符号

`MVTaskHandler`、`MLogAnalyzeTask`、`SessionPool`、`is_mv_task_canceled_manually`、`ERR_MV_REFRESH_HANDLER_NOT_REGISTERED`、`ERR_MV_LOG_PURGE_HANDLER_NOT_REGISTERED`、`ERR_MV_TASK_CANCELED_MANUALLY`。

`MLogAccumulationTask` 包含日志的 schema、表名和告警行数阈值。新增的 `MVTaskHandler` 方法负责刷新告警写入与清理、日志计数、集群 TSO 及历史回收。

`MLogAnalyzeTask` 保存候选日志的 schema、日志名、触发原因和比例；处理器提供候选批量加载及按 ID 执行 ANALYZE 的入口。

## 执行流程

调度器把取消上下文、会话池和对象 ID 交给处理器。刷新和清理返回可选的下一次时间；`None` 表示任务已无后续计划。手动取消分支可把退避时间持久化并返回实际采用的时间；元数据加载返回按 ID 索引的完整快照。

## 数据与状态

接口本身无共享可变状态。任务时间使用 `time_proxy::Timestamp`，元数据使用有序映射；默认刷新和清理实现返回明确的“未注册”错误，其余辅助入口提供无副作用默认值。

## 依赖与调用关系

`service::MVService` 是主要调用方；具体 domain/SQL 实现由后续提交接入。任务结构来自 `service`，取消信号来自 `server_maintainer`，会话池由上层注入。

正式实现为会话层 `SqlMaintenance`。任务处理接口用于在调度层集中执行 owner 校验、重试和指标记录。

## 错误处理与边界

手动取消识别采用包含匹配，保留 Go 对包装错误的兼容语义。未注入业务处理器时不会静默成功；默认刷新和清理分别返回稳定错误文本，供调用方和测试判定。

## 并发与资源生命周期

三个接口均要求 `Send + Sync`，允许执行器工作线程并发调用。上下文和会话池只借用到单次调用结束，任务对象的生命周期由服务调度层管理。

## 与 Go 版本的对应关系

覆盖该提交 `MVTaskHandler` 的六组操作和手动取消错误识别。Rust 用 `Option<Timestamp>` 表达 Go 的零时间，避免把 Unix 纪元与“无下一次计划”混淆。

告警和历史维护接口对应 `cf7274314825133a6e2411f4b13d76f10d482663` 的 `MVTaskHandler`。

候选描述与分析接口对应 `e51a8506edf7cd4b7970c592fb40d26f55250dd1`。

## 扩展指南

新增持久化操作应先加入此边界并提供明确默认失败语义，再由服务调度层调用；不要把 SQL/domain 细节放入调度模块。
