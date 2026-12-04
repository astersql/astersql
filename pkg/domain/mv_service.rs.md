# `pkg/domain/mv_service.rs` 逻辑说明

## 文件定位

Domain 的自动物化视图维护生命周期入口。

## 核心职责

注册调度器，绑定 DDL 事件，启动和关闭本地调度与跨实例广播。

## 主要符号

`register_mv_service`、`register_mv_service_ddl_handler`、`start_mv_service`、`stop_mv_service`。

## 执行流程

注册时立即标记元数据待获取。owner notifier 处理 MV/MLog 的建删、修改和切换后唤醒调度，并尝试入队跨实例通知。观察 etcd 键后重新获取任务元数据。

注册时将 Domain 已加载的两项历史保留变量应用到服务，保证启动和运行期更新使用相同的设置入口。

## 数据与状态

Domain 保存服务、取消令牌、合并通知通道和所有线程句柄。

## 依赖与调用关系

调用 MVService、DDL notifier 和已有的 namespaced etcd 的 KV/Watch 接口。

## 错误处理与边界

无 etcd 仍执行本地维护。观察中断自动订阅，连续失败后退避，panic 增加 Domain 和 MV 的指标。

## 并发与资源生命周期

DDL 回调持有调度器的弱引用。Domain 关闭取消监听和调度，并等待注册线程退出。

## 与 Go 版本的对应关系

对应 Go #72540 的 Domain 接线和通知键。既有 Rust notifier 由 serving DDL owner 生命周期驱动。

## 扩展指南

扩展 DDL 过滤时，应维护事件动作和区分普通表与 MV/MLog 的条件。
