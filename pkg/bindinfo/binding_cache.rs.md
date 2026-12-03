# `pkg/bindinfo/binding_cache.rs`

## 文件定位

定义 `BindingCache`，提供按完整 SQL digest 精确访问、按 no-DB digest 跨库匹配、容量调整、占用统计和关闭清理。

## 核心职责

1. 定义 `BindingCache`，提供按完整 SQL digest 精确访问、按 no-DB digest 跨库匹配、容量调整、占用统计和关闭清理。
2. 用 `bindingCache` 实现一个由 `HashMap`、插入顺序队列和双向摘要索引组成的内存缓存；容量超限时按插入顺序淘汰，而不是按读取热度更新的严格 LRU。
3. 用 `digestBiMap`/`digestBiMapImpl` 维护双向摘要索引，为跨库匹配提供只读候选快照。
4. 定义 `BindingCacheUpdater`，按摘要归并全量或增量记录，先批量删除再写入最终版本，推进同步水位线并回写绑定使用信息。

该文件不负责创建、删除或校验业务绑定，也不直接执行优化器匹配主链；这些职责分别位于 `binding_operator.rs`、`binding.rs` 和调用缓存的会话/运行时模块。

## 主要符号

- `bindingCacheTestKey: &str`：测试上下文键的 Rust 对照符号；当前 Rust 缓存实现没有读取它，因而不具备 Go 的淘汰回调注入语义。
- `BindingCacheUpdater: BindingCache`：全局缓存的扩展接口。`LoadFromStorageToCache(fullLoad, fromRemote)` 负责加载，`UpdateBindingUsageInfoToStorage` 负责回写，`LastUpdateTime` 暴露增量水位线。
- `bindingCacheUpdater`：组合缓存与持久化存储。`reload_lock` 串行化同一更新器的重载，`lastUpdateTime` 保存水位线。
- `NewBindingCacheUpdater(store, max_cost)`：全局缓存构造入口；由 `binding_handle.rs::NewBindingHandle` 调用。
- `apply_bindings`：折叠每个 SQL digest 的时间线，记录需要删除的条目和最终写入顺序。
- `digestBiMap`、`DigestMaps`、`digestBiMapImpl`、`newDigestBiMap`：双向摘要索引接口、锁内状态、实现和构造器。`Add` 保留已经登记的映射。`DelBatch` 批量清理两个方向，为每个受影响的桶最多发布一次新版本。
- `BindingCache`：要求实现 `Send + Sync`。绑定读取共享 `Arc<Binding>`，`RemoveBindings` 接受一批 SQL digest。
- `CacheState`：一把 `RwLock` 下的主表 `bindings`、FIFO 队列 `insertion_order`、估算占用 `usage` 与容量 `capacity`。
- `bindingCache`、`newBindingCache(maxCost)`：默认缓存及构造器；负容量被钳制为 0。
- `bindingCache::evict_to_capacity`：循环弹出最早插入的 digest，扣减 `Binding::size().ceil()` 后清理双向索引，直到 `usage <= capacity`。

本文件没有条件编译项；独立单元测试由 `lib.rs` 中的 `#[cfg(test)] mod binding_cache_test` 接入，而不是内嵌在生产源文件中。

## 执行流程

全局缓存初始化链为 `binding_handle.rs::NewBindingHandle -> NewBindingCacheUpdater -> newBindingCache -> newDigestBiMap`。操作器完成持久化写入后，`binding_operator.rs::{CreateBinding, DropBinding, SetBindingStatus}` 调用 `LoadFromStorageToCache(false, false)` 刷新缓存。

加载流程如下：

1. `fullLoad == true` 时以 `BindingTime::default()` 为边界，否则读取 `lastUpdateTime`。
2. 调用 `BindingStore::read_bindings_since(boundary)`。读取失败立即返回，缓存和水位线保持现状。
3. 按 `(UpdateTime, CreateTime)` 稳定排序。首次看到某个摘要时读取其缓存值，随后对这个摘要的每条记录调用 `pickCachedBinding`。同更新时间优先保留已有的有效版本。生效的墓碑记为删除，重建记录获得新的候选顺序。
4. 集中清理墓碑，再把每个摘要的最终有效版本写入一次。删除先释放容量，重建项排在期间新加入的同桶候选后面。
5. 尝试写完各摘要后发布水位线。水位线涵盖本批最新的墓碑和无效记录。写入单条记录失败会输出诊断，随后继续处理本批其他记录。

写入流程 `SetBinding` 先调用 `noDBDigestFromBinding` 解析 `BindSQL` 并计算去库名摘要。只有解析成功才取得写锁并修改状态：覆盖时先扣旧值占用、移除旧队列位置，再加新值占用并把 digest 放到队尾；随后更新摘要索引并同步淘汰。重复设置同一 digest 因而不增加条数或累计占用，同时会把该项视为最新插入项。

匹配流程 `MatchingBinding` 在缓存读锁下取得某 no-DB digest 的候选快照并收集现存绑定，然后交给 `binding.rs::crossDBMatchBindings`，按表名、库名和通配符规则挑选已启用的候选。候选同样精确时保留靠前的匹配。精确读取、全量枚举、删除、容量调整和关闭由相应的 trait 方法完成。`GetAllBindings` 按 `SQLDigest` 排序。

## 数据与状态

权威条目保存在 `CacheState.bindings`，跨库摘要保存在 `digestMap`。写入、批量删除、淘汰和关闭均同步更新两者。批量删除按成功移除的条目扣减占用，并一次扫描 FIFO 队列清理队列位置。重复删除和未知摘要对占用无影响。`usage` 仅统计当前绑定的 `size().ceil() as i64` 之和。

候选桶以 `Arc<Vec<String>>` 共享。读取克隆句柄即可取得快照，缺失桶返回 `None`。追加对独占桶直接扩展，仍有读者时先复制。批量删除保留存活项的顺序，清空的桶直接移除，已发布的旧快照由持有者继续使用。

容量始终非负。单个绑定大于容量时，它在写入后会立即被 FIFO 淘汰；容量缩小时 `SetMemCapacity` 同步淘汰到限额内。读取不会改变顺序，因此这里的“新旧”是最近写入顺序，不是最近访问顺序。

`Arc<Binding>` 允许缓存、调用者与存储同步逻辑共享绑定。`GetBinding`、`GetAllBindings` 和匹配结果均克隆 `Arc`，不是深拷贝；关闭或淘汰只移除缓存引用，外部已持有的 `Arc` 仍可存活。更新时间水位线单独由 `lastUpdateTime: Mutex<BindingTime>` 保存。

## 依赖与调用关系

上游直接关系由 RustCodeGraph 确认：

- `binding_handle.rs::NewBindingHandle` 调用 `NewBindingCacheUpdater`，并把结果同时交给全局 `BindingHandle` 和 `BindingOperator`。
- `session_handle.rs::NewSessionBindingHandle` 调用 `newBindingCache(i64::MAX)`；创建、删除、匹配、状态编码和关闭均通过 `BindingCache` 接口完成。
- `binding_operator.rs` 在创建、逻辑删除和状态变更持久化成功后调用更新器的增量加载方法。
- `binding_cache_test.rs` 直接调用 `newBindingCache`、`newDigestBiMap` 和各缓存方法验证局部不变量。

主要下游关系为：`BindingStore::read_bindings_since` 提供持久化记录；`pickCachedBinding` 处理版本/墓碑；`noDBDigestFromBinding` 解析绑定 SQL 并生成索引键；`crossDBMatchBindings` 完成候选语义匹配；`updateBindingUsageInfoToStorage` 按批次及写入节流规则调用 `BindingStore::save_usage`。标准库的 `HashMap`/`VecDeque` 保存数据，`Arc`/`Mutex`/`RwLock` 提供共享所有权与同步。

## 错误处理与边界

- 存储读取错误、直接调用 `SetBinding` 的 SQL 解析错误和使用信息回写错误均通过 `Result<T, BindError>` 返回。重载中的单条写入错误沿用 Go 的继续加载规则。
- `SetBinding` 在任何状态修改前计算 no-DB digest，所以无效 `BindSQL` 不会污染主表、队列、占用或摘要索引；`binding_cache_test.rs::invalid_binding_sql_is_rejected_without_mutating_cache` 明确覆盖此边界。
- 锁中毒采用 `expect(...)`，会 panic，而不是转换为 `BindError`。摘要索引与缓存状态分别加锁；代码固定先持有缓存写锁再调用摘要索引写操作，当前文件中没有相反的嵌套顺序。
- `fromRemote` 在 Rust 实现中以 `_fromRemote` 接收但完全忽略；`memQuota` 也未参与动态配额同步。不得据此宣称已经具备 Go 的远端日志或运行时配额刷新行为。
- `CreateTime` 用于确定读取记录的处理顺序。`pickCachedBinding` 根据 `UpdateTime` 选出同时刻首个有效候选。
- 批量删除期间缓存主表和索引保持一致。匹配请求可以在删除和后续写入之间看到新的候选集合。

## 并发与资源生命周期

`BindingCache`、`digestBiMap`、`BindingStore` 均要求 `Send + Sync`。缓存与摘要索引各持有一把 `RwLock`，组合访问按缓存、索引的顺序加锁。更新器的重载锁覆盖水位线读取、存储读取、批量删除、写入和水位线发布。独立的水位线互斥锁允许 `LastUpdateTime` 在存储读取期间读取已发布的值。

`Close` 同步清空主表、队列、占用和摘要索引，随后仍可写入新绑定。快照和绑定在最后一个 `Arc` 引用释放时回收。会话级批量操作另由 `session_handle.rs` 的 `operation_lock` 同步。

## 与 Go 版本的对应关系

接口形状和主链与 `pkg/bindinfo/binding_cache.go` 对齐：两者都有更新器、摘要双向映射、缓存抽象、跨库匹配、存储加载与使用信息回写；Rust 的独立测试也复刻了 Go 的跨库索引、重复写入、容量淘汰等用例意图。

实现存在以下已验证差异：

- Go 底层使用 Ristretto，带异步缓冲、准 LRU/准入策略、淘汰/拒绝回调、指标和关闭标志；Rust 使用同步 `HashMap + VecDeque` FIFO，写入操作完成时结果已可见，无淘汰日志或指标副作用，`Close` 后可复用。
- Go 增量加载会读取全局动态配额、应用 10 秒时钟偏差容忍、记录日志与 Prometheus 指标；Rust直接以精确水位线调用抽象存储，`fromRemote` 与 `memQuota` 未发挥作用。
- Go 的使用信息回写检查全局开关并捕获 panic；Rust直接调用 `utils.rs::updateBindingUsageInfoToStorage`，没有本文件级开关或 panic 恢复。
- 两边保持已有 SQL digest 的第一条映射，并按插入顺序发布候选快照。Rust 通过 `Arc` 共享候选桶，持有旧快照时追加会复制该桶。`All` 和 `GetAllBindings` 仍提供排序结果。
- 构造参数也不同：Go 更新器接受会话池并从全局变量取配额，Rust接受 `BindingStore` 与显式容量；这是 Rust 持久化适配边界的设计，不应与 Go 的会话池实现混用。

因此该 Rust 文件保留了核心绑定缓存语义，但不是 Go 运行时、观测性和淘汰算法的逐项等价实现。

## 扩展指南

- 修改淘汰策略时应集中调整 `CacheState`、`SetBinding` 与 `evict_to_capacity`，并在独立的 `binding_cache_test.rs` 增加访问顺序、覆盖、超大单项、容量为零和缩容用例；若要声称 LRU，必须让读取更新热度并验证并发下顺序。
- 修改摘要索引时保持两个方向、主缓存和淘汰路径一致，复核 `TestBindingCacheDigestSnapshot` 和 `TestBindingCacheBatchDelete` 的快照、去重和批量分配量断言。
- 修改加载水位线或多节点时间语义时，应同步审查 `BindingStore::read_bindings_since`、`pickCachedBinding` 和 `binding_operator.rs` 的刷新调用；补充更新器专用测试，覆盖墓碑、同时间戳、读失败、批次中途解析失败、并发加载与水位线不回退。
- 若补齐 Go 的动态配额、时钟容忍、指标、日志、使用信息开关或关闭语义，应明确新增适配接口，而不是复用当前未使用的 `memQuota` 字段制造隐式行为；同时核对 Go 测试 `TestBindCache`、`TestBindingCacheEvictLog` 的原始意图。
- 调整返回类型或可变性时要审查所有 `Arc<Binding>` 持有者。现有 API 返回共享对象，不能假设淘汰或关闭会使调用者手中的绑定立即失效。
- 测试继续放在同目录独立文件 `pkg/bindinfo/binding_cache_test.rs`，并由 `lib.rs` 的 `#[cfg(test)]` 模块声明接入，不要把测试逻辑放回生产源文件。
