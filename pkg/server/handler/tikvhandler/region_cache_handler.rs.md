# `pkg/server/handler/tikvhandler/region_cache_handler.rs`

## 文件定位

对应 Go `region_cache_handler.go`，处理 TiKV leader 驱逐后的本地 RegionCache 查询和刷新请求。

## 核心职责

校验目标 `store_id`，选择进程内支持 RegionCache 刷新的 Store，执行读取或启动操作，并返回跨 Store 的 JSON 聚合快照。

## 主要符号

- `RegionCacheAction` 表示由 status router 限定的读取或刷新操作。
- `region_cache_response` 从 driver 拿到 Store 快照，并将当前服务器的主 Store 放在首位。
- `serve_region_cache` 解析查询参数、派发操作并生成响应。
- `CacheState`、`StoreDetail`、`CacheResult` 描述聚合状态和可选的逐 Store 明细。

## 执行流程

查询参数沿用 Go 的首值行为，保留字面量 `1` 和 `true` 作为布尔开关。GET 根据当前计数和刷新进度计算每个 Store 的就绪值。POST 可先重置空闲任务，再请求后台刷新并使用启动快照的就绪值。单个 Store 的重置错误会跳过该 Store 的启动，其余 Store 继续处理。

## 数据与状态

聚合结果累加 `remaining` 和 `failed`，将任意 Store 的刷新进度合并到 `in_progress`，并使用最早的正数 `observed_at`。存在未就绪 Store、非零计数或进行中的任务时，聚合 `ready` 为 false。只有显式请求 `detail` 才返回 `stores`，空诊断字段按 Go JSON 约定省略。

## 依赖与调用关系

`pkg/server/http_status.rs` 注册两个路由并生成 wire 响应。driver 的 `ListCachedStores` 提供进程内 Store，`StoreCacheRefresh` 提供状态、启动和重置。driver 缓存以 cluster/keyspace 为身份去重。

## 错误处理与边界

缺少或非法的 `store_id` 返回 400，所有 Store 缺少相应能力时返回 501。聚合响应最多返回八条 Store 调用错误，明细保留各 Store 的错误。后端刷新诊断由快照的计数与就绪字段表达。

## 并发与资源生命周期

状态端口只处理快照和刷新派发。后端负责后台任务的生命周期、并发复用和截止时间，HTTP 请求的断开不会中断已选定 Store 的派发。存储缓存锁和 Store 锁在调用刷新能力前已释放。

## 与 Go 版本的对应关系

对应来源 `f0a0a80a3400e8fd0fd38738f5198178709ee4fc` 的 HTTP 编排。Go 的 RegionCache 探针和后台任务来自 client-go。Rust 生产后端将三种操作委派给 client-rust 的真实事务路由缓存。

## 扩展指南

生产实现应在相同 Store 的真实路由缓存上实现 `StoreCacheRefresh`，沿用现有计数及启动快照语义。handler 回归放在独立的 `region_cache_handler_test.rs`，路由和 Store 生命周期分别使用 server 与 driver 的既有测试模块。
