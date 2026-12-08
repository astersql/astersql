# `pkg/mvservice/metrics_reporter.rs` 逻辑说明

## 文件定位

MV 调度器的 Prometheus 报告器。

## 核心职责

周期上报各执行器状态和累计事件，记录调度器事件及单次操作耗时。

## 主要符号

`PrometheusReporter`、`report_executor`、`set_status`。

## 执行流程

每轮读取刷新、清理和 MV 日志分析快照，按分量发布即时状态和累计值的正增量；分析执行器使用 `mvlog_analyze` 标签。

服务快照同时上报刷新预警、刷新超期和日志积压的当前计数。快照已应用刷新告警的指标 owner 规则。

## 数据与状态

互斥锁保存三份上一轮快照，Prometheus 向量存储各标签样本。

## 依赖与调用关系

实现 `MVMetricsReporter`，复用 `astersql-metrics` 收集器。

## 错误处理与边界

空事件名跳过；内部计数回落时从新基线累计。Rust `Duration` 不接受负耗时。

## 并发与资源生命周期

报告快照串行更新。操作计时和事件可由执行器直接写入线程安全的收集器。

## 与 Go 版本的对应关系

对应 Go #72540 的 `metrics_reporter.go`，指标名称、标签和值与 Grafana 契约相同。

来源提交 `cf7274314825133a6e2411f4b13d76f10d482663` 的三个新增告警状态采用相同的 Prometheus 标签。

来源提交 `e51a8506edf7cd4b7970c592fb40d26f55250dd1` 增加第三个 `mvlog_analyze` 执行器快照与累计增量。

## 扩展指南

新增状态时使用调度器中的现有分量和指标标签。
