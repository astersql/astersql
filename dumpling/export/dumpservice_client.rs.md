# `dumpling/export/dumpservice_client.rs`

## 文件定位

外部导出服务的 Unix 套接字 HTTP/2 客户端。

## 核心职责

编码分片与数据请求，校验区间覆盖，读取二进制 KV 帧和结束 trailer。

## 主要符号

`parse_socket_url`、`Client::shards`、`Client::scan`、`Scan::read_row`、`Scan::close`。

## 执行流程

先验证地址，再在首个请求时拨号。分片响应先解码再校验。扫描读取两个小端长度和值，帧边界到达 EOF 时验证结束状态。

## 数据与状态

`Range` 保存逻辑键的半开区间。流缓存只保留当前 HTTP/2 数据块、读取缓冲区和调用方复用的 KV 缓冲区。

## 依赖与调用关系

`kv_source.rs` 和 `kvsource_metadata.rs` 使用客户端。连接、流量控制和 trailer 由 Tokio UnixStream 与 h2 提供。

## 错误处理与边界

非法地址、HTTP 错误、区间缺口、反序和越界、截断帧以及缺失或失败 trailer 均返回错误。

## 并发与资源生命周期

客户端复用一条 HTTP/2 连接。请求和读流响应 Dumpling 上下文取消。扫描提前关闭只释放自己的流。最后一个客户端或扫描所有者释放传输运行时及套接字。

## 与 Go 版本的对应关系

对应 `dumpling/dumpservice/client.go` 的地址校验、分片查询、帧协议和完成状态。服务进程由外部管理。

## 扩展指南

扩展协议时，使用独立测试通过 Unix 套接字验证请求、HTTP/2 trailer、取消和资源释放。
