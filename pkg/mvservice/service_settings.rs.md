# service_settings.rs

## 文件定位

`pkg/mvservice/service_settings.rs` 定义物化视图调度服务的构造配置和运行时更新入口，对应 Go 提交 `4f84350e6629967772323969c95ce2686c092e69` 的 `service_settings.go`。

## 核心职责

提供安全默认值、规范化无效配置、拆分刷新与清理并发、构造 `MVService`，并在运行时更新抓取周期、重试退避、任务并发比例和背压控制器。

## 主要符号

`Config`、`TaskBackpressureConfig`、`default_mv_service_config`、`default_mv_task_max_concurrency`、`MVService::new`、`set_task_max_concurrency`、`set_refresh_task_concurrency_ratio`、`set_task_backpressure_config`。

## 执行流程

构造时先把总并发和比例限制到安全范围，保证刷新与清理各至少一个执行槽位，再创建哈希归属器和两个任务执行器。需要严格校验的毫秒周期、重试上下界和背压阈值通过设置入口验证；运行时更新同时写入服务快照和对应执行器。

## 数据与状态

并发比例保存为原子浮点位模式，两类实际并发分别保存为原子整数；抓取与重试周期保存为毫秒原子值；背压配置由读写锁保护。默认总并发取可用并行度且不少于二。

## 依赖与调用关系

配置模块构造 `service::MVService`，调用 `executor::TaskExecutor` 的并发与背压更新入口，并使用 `backpressure::CPUMemBackpressureController` 实现 CPU/内存阈值控制。

## 错误处理与边界

总并发小于二时提升为二；比例不在开区间 `(0,1)` 时恢复默认值。抓取和重试周期必须至少一毫秒，重试基础值不能大于上限，CPU/内存阈值必须落在闭区间 `[0,1]`；构造阶段违反严格约束时与 Go 一样立即 panic。

## 并发与资源生命周期

运行时配置可并发读取；更新并发时先计算同一总量下的刷新/清理拆分，再同步两个执行器。背压控制器以同一个 `Arc` 安装到两个执行器，清空阈值时同时移除。

## 与 Go 版本的对应关系

覆盖该提交的默认配置、规范化、并发拆分、构造、动态并发、抓取周期、指数退避和背压设置。Rust `Duration` 不表达负值，因此对应 Go 的负超时自然收敛为非负类型边界。

## 扩展指南

新增配置时同时定义默认值、构造应用、运行时读取和边界测试；会影响两个执行器的配置必须保持原子快照与真实执行器状态一致。
