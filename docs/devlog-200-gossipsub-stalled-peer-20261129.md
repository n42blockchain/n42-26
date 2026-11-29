# devlog-200：gossipsub 单向卡死的链路自动复位（14c，2026-11-29）

## 现象

混合矩阵 mxa1/mxa2 中，n42-26 成员 4 对某一个对端（mxa1 为 n42-26 v3，mxa2 为 n42-rs m2）持续打印
gossipsub `Send Queue full. Could not send Rpc.`：开轮几分钟后开始，每分钟速率恒定（每条 RPC 都被丢），
直到这条连接因进程被杀而重建才停止。出块不受影响（共识消息经其他 mesh 路径到达）。

## 复现与根因

本地 5 节点 n42-26 网络（CPU 64-127，端口 +2000，mxa2 创世与 rs 的分片 30 tx/s 负载，
`libp2p_gossipsub::handler=debug,libp2p_swarm=debug`）在 15 分钟内复现两次：

1. 接收端 inbound 流解码一帧失败（DEBUG 级，矩阵的 info 日志看不到）：
   v4 12:23:35.398Z `failed to decode Protobuf message: Message.topic: Rpc.publish: invalid string value: data is not UTF-8`；
   v0 12:37:24.68Z `Rpc.publish: invalid wire type value: 7`。
2. libp2p-gossipsub（git 6348a0be，0.50）的 handler 随后把该 inbound 流置为 `Closing`（半关闭、不 reset）并不再读取。
3. 发送端收不到任何错误：v1 继续向 v4 写到 12:24:10（yamux 窗口写满），之后停在 `PendingSend`；
   同一对端的所有连接共用一个发送队列，没有 handler 再去取，12:27:24 队列满，之后每条 RPC 都被丢。

解码失败本身的来源（帧错位）尚未查明：链路有 Noise 认证，字节不会在传输中损坏，错位发生在某一端的分帧。
上游 PR 6695（validate_rpc_limits 用整个读缓冲比较 max_transmit_size）不是本例的触发：n42-26 的上限为
78,293,706 B，日志中没有 "exceeds maximum"，失败都来自 prost 解码。

## 处理（本分支）

- `n42-network::gossipsub::stall::StallTracker`：按对端记录 gossipsub `Event::SlowPeer`（行为层每个
  heartbeat 对发送失败的对端报一次，700 ms）。连续上报（相邻两次间隔 ≤ 2 s）满 10 s 视为卡死。
- 服务层收到卡死判定后 `disconnect_peer_id`，打印 WARN 与 `n42_gossipsub_stalled_peer_resets_total`；
  受信对端由 `ReconnectionManager` 每 5 s 重拨，新连接带来新的队列与新的流。
- 考虑过的替代：直接 patch gossipsub 让解码失败时 reset 流（需要 vendor 整个 crate，且只修半关闭不修错位）；
  升级 gossipsub 0.51（需 MSRV 1.89 与一系列依赖变化，矩阵期间不换）。复位方案与两者都兼容，作为纵深防御保留。
- 突发负载导致的短暂队列满在几个 heartbeat 内排空，不会触发（单测覆盖 8 s 突发/3 s 排空的交替）。

## 后续

- 诊断版：接收端解码失败时 hexdump 缓冲区，发送端按子流统计写出字节与完整帧数，确认错位来源。
- 矩阵结束后与 n42-rs 一起升级 gossipsub 0.51.x；若半关闭仍在，再补 reset-on-error。
