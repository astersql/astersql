# `pkg/session/runtime/mv_service.rs` 逻辑说明

## 文件定位

真实 SQL 会话与 MV 调度服务之间的入口。

## 核心职责

按 ID 找到维护对象，读取持久化计划，执行自动 FAST 刷新及日志清理，持久化手动取消的退避。

## 主要符号

`SqlMaintenance` 实现 `ServerDiscovery`、`MVTaskHandler`、`MVMetricsReporter` 和会话资源边界。

## 执行流程

读取非空 NEXT 时间作为候选。执行时从 InfoSchema 按 ID 定位，通过 restricted SQL 调用既有运行时，再读取更新后的时间。取消退避使用悲观事务锁住同一计划行后更新。

## 数据与状态

两个任务类型共享目标表、ID 和计划时间的列定义。系统表以 Unix 秒存储，调度器以 Unix 纳秒计时。

## 依赖与调用关系

使用 Domain 的 server-info 和规范 SQL 会话，委托指标报告器与原有刷新及清理运行时。

## 错误处理与边界

对象已删除或计划为空时结束调度；手动取消映射到调度器的已知错误；锁冲突返回未应用，计划解释失败时保留 cooldown。

## 并发与资源生命周期

每次工作独占一个会话，任务之间不共享会话变量和事务。helper 仅持有 Domain 的弱引用。

## 与 Go 版本的对应关系

对应 Go #72540 的 `service_helper.go`，SQL 特性保留在 Go 已有对应的 Rust executor 路径。

## 扩展指南

调整重排策略时验证计划行的锁顺序、NULL、计算失败和更新回滚。
