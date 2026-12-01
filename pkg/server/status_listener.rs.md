# `pkg/server/status_listener.rs`

## 文件定位

本文件位于 status HTTP 的监听与单连接请求线程之间，负责把裸 `TcpListener/TcpStream` 包装成可统一关闭的监听器和连接。它对应 Go 来源提交 `07b758bf9383caa3fb3e706de44c06b011862540` 新增的 `statusListener/statusConn` 生命周期语义。

## 核心职责

1. 接受 status TCP 连接，并在交给 HTTP/TLS 读取前登记其可关闭 clone。
2. 请求线程结束时从活动连接表注销对应 socket。
3. Server 关闭时幂等关闭监听入口，并对全部已登记连接执行双向 shutdown。
4. 解决 Close 与正在进行的 Accept 重叠时，连接在关闭标志设置后才返回而漏出的问题。

## 主要符号

- `StatusAcceptor`：监听入口的内部抽象，只暴露 `accept` 和 `close`；生产实现为 `TcpStatusAcceptor`，测试用延迟实现可精确控制竞态顺序。
- `TcpStatusAcceptor`：在 `Mutex<Option<TcpListener>>` 中拥有底层监听器。生产 listener 为 nonblocking，因此 `accept` 持锁时间有界；`close` 通过取出 listener 释放监听 socket。
- `StatusState`：保存 `closed`、单调回绕的连接 ID 和 `HashMap<u64, TcpStream>` 活动连接表。
- `StatusListener`：可 clone 的共享监听器，封装 accept、登记、关闭和地址读取。
- `StatusConnection`：交给 HTTP/TLS 请求线程的连接包装；实现 `Read/Write`，Drop 时按 ID 注销。

## 执行流程

1. `Server::start_status_http` bind 并设置非阻塞后调用 `StatusListener::new`；构造器读取本地地址，并把 listener 放进生产 acceptor。
2. `StatusListener::accept` 先检查 closed，再调用底层 accept。成功后 clone 一份 socket 作为关闭句柄。
3. accept 返回和登记之间再次锁住 `StatusState` 检查 closed。若 Close 已经发生，则立即 shutdown 新 socket 并返回 `NotConnected`；否则分配 ID、把 clone 插入连接表，并返回 `StatusConnection`。
4. status worker 为返回的连接创建请求线程。明文直接交给 `serve_stream`；TLS 则由 rustls 包装同一个 `StatusConnection` 后再读取。
5. 请求自然完成时 `StatusConnection::drop` 删除活动表条目。Server 关闭时 `StatusListener::close` 设置 closed、一次性移走连接表、关闭底层监听器，再逐条 shutdown。

## 数据与状态

`StatusListener` 的 clone 共享同一个 `Arc<StatusListenerInner>`。内部地址在构造后不变；关闭标志、连接 ID 与活动表由单个 Mutex 保护。活动表保存 `TcpStream::try_clone` 的结果，不拥有请求线程正在读写的那个 handle，但任一 clone 上的 `shutdown(Both)` 都会中断同一 socket 的阻塞 I/O。

ID 只用于在 Drop 时删除正确条目，不对外暴露，也不承载协议连接 ID。关闭时用 `mem::take` 在锁内一次性清空表，实际 socket shutdown 在锁外执行，避免连接析构或系统调用延长临界区。

## 依赖与调用关系

上游：

- `pkg/server/http_status.rs::Server::start_status_http` 创建、clone 并把 listener 分别交给 Server 与 status worker。
- `pkg/server/server.rs::Server::{set_status_listener,close_listeners,drop}` 保存并关闭 listener。

下游：

- `std::net::{TcpListener,TcpStream,Shutdown}` 提供监听、连接 clone 和双向关闭。
- `pkg/server/http_status.rs::serve_status_loop/serve_stream` 消费 `StatusConnection` 的 `Read/Write` 实现。
- `pkg/server/status_listener_test.rs` 覆盖真实 Server 关闭和受控 Accept/Close 竞态。

## 错误处理与边界

构造时读取本地地址失败、accept 失败或 clone socket 失败均保留原始 `io::Error`。关闭后调用 accept，或 accept 在关闭后才返回连接，统一产生 `ErrorKind::NotConnected`。clone 失败和关闭竞态都会尽力 shutdown 已接受 socket，避免错误路径泄漏。

`close` 幂等：首次设置 closed 并执行资源释放，后续直接成功。关闭活动连接时忽略逐条 shutdown 错误，因为目标是尽力打断所有请求，底层 listener 的关闭结果仍作为函数结果返回。

生产 listener 必须在包装前设置 nonblocking；`TcpStatusAcceptor::accept` 为保护 listener 所有权会持有互斥锁，若未来传入 blocking listener，关闭线程可能等待 accept 返回。当前唯一生产入口满足此前提。

## 并发与资源生命周期

关闭与 accept 的关键竞态由两次 closed 检查封闭：第一次避免关闭后进入系统 accept，第二次处理“检查时未关闭、底层 accept 返回前已关闭”的窗口。Close 在锁内先发布 closed 并移走现有连接，因此第二次检查不会把新连接加入已被遍历的旧表。

请求线程只持有 `StatusConnection`，其中对 listener 内部状态是 Weak 引用，不会因为连接未完成而延长整个 listener 的 Arc 生命周期。Server 与 status worker 各持有一个 `StatusListener` clone；显式 close 共享状态后，worker 下一次 accept 收到关闭错误并退出。

## 与 Go 版本的对应关系

Go `statusListener` 嵌入 `net.Listener`，用 mutex、closed 和 `map[*statusConn]struct{}` 跟踪连接；Rust 使用共享 inner、ID 映射和 socket clone 表达相同行为。Go 的 `statusConn.Close` 主动从 map 删除；Rust 的 `StatusConnection::drop` 在所有自然/错误退出路径自动注销。

Go 只在非 diagnostic 模式包装 listener，因为 diagnostic HTTP 绕过 cmux 且由 net/http 跟踪连接。Rust 没有 cmux/net/http 分层，明文、TLS、完整 status 与 diagnostic 都由本地请求线程直接阻塞读取，所以统一包装才能保持相同的关闭结果。此适配只改变资源生命周期，不扩展 cmux、gRPC 或完整 net/http 能力。

## 扩展指南

- 新增 status 协议或 TLS 分支时必须继续传递 `StatusConnection`，不能提前取回裸 `TcpStream` 绕过登记。
- 若改为异步 runtime，应保留“关闭标志先发布、accept 返回后二次检查、活动连接统一取消”三项不变量，再替换具体锁和 I/O 类型。
- 若生产 accept 改为 blocking，必须为底层 listener 增加可从其他线程可靠唤醒/关闭的机制，不能继续依赖当前互斥所有权实现。
- 测试继续放在独立 `pkg/server/status_listener_test.rs`，至少保留 silent TCP、partial HTTP、silent TLS 和 Close-during-Accept 四类场景。
