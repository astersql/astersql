# `pkg/executor/import_into_query.rs`

## 文件定位

为 NextGen 的 `IMPORT INTO ... FROM SELECT` 建立 DXF worker 执行计划，并定义提交端回填查询作业信息所需的最小结果模型。

## 核心职责

- `RunsQueryOnWorker` 只在 NextGen 且数据源为查询时启用远端查询执行；Classic 仍走原有本地 SELECT 管线。
- `PrepareImportQueryPlan` 要求 MV maintenance 和 Global Sort，捕获 `QuerySource`，将数据源标为 Query，并按节点 CPU 设置 `ThreadCnt`、固定 `MaxNodeCnt = 1`。
- `QueryTaskResponse` 承载 query job ID 和展示文本，使顶层 executor 不必复用文件导入的结果解释。

## 边界与验证

本文件只负责提交侧计划，不执行 SELECT；worker 运行时位于 `pkg/session/runtime/import_query.rs`，DXF 管线位于 `pkg/dxf/importinto/task_executor.rs`。测试在独立的 `import_into_query_test.rs`，覆盖计划约束、资源参数和 query source 持久化。
