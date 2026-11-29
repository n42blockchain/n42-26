# devlog-210：`N42_H2_IDENTIFY_PRIVATE`——只拨静态对端地址（2026-11-29）

## 背景

n42-rs 在混合客户端轮次里于节点之间放 netfault 代理做故障注入。n42-26 节点会绕过代理：
libp2p identify 把对端的真实监听地址告诉本节点，本节点把它缓存下来，之后请求/响应拨号和重连
都直连该地址。n42-rs 已有等价开关 `N42_H2_IDENTIFY_PRIVATE=1`（分支 `feat/devnet-netfault-proxy`，
`crates/n42/h2-net/src/transport.rs` 的 `identify_addrs_private`），测试编排用的就是这个名字，n42-26 沿用同名同义。

## 绕过路径（默认模式下）

1. **identify 宣告**：identify 的 `listen_addrs` 带本节点全部监听地址。
2. **identify 缓存**：identify 行为自带 100 项 `PeerCache`，每个新地址发出
   `ToSwarm::NewExternalAddrOfPeer`，swarm 把它广播给所有行为；各 request-response 行为的
   `PeerAddresses` 因而缓存这些地址，identify 自身在 `handle_pending_outbound_connection` 里也返回它们。
   于是对已断开对端的 `send_request` 以 peer id 拨号时会并发拨所有学到的地址。
3. **重连地址被替换**：`handle_identify_event` 对验证者执行
   `reconnection.register_peer(peer, info.listen_addrs, true)`，非空地址会**替换**静态地址，
   重连从此拨 identify 宣告的第一个地址。
4. **Kademlia / mDNS**：identify 地址写入 Kademlia；Kademlia 路由表、查询结果和 mDNS 发现
   也会产生地址并直接拨号或注册重连。

## 设计

开关 `N42_H2_IDENTIFY_PRIVATE`，`1`/`true`/`on`/`yes`（忽略大小写和空白）开启，默认关闭。

- `TransportConfig::identify_private`（`for_network_size` 和 `Default` 都从环境读取）：
  identify 配置 `with_hide_listen_addrs(true).with_cache_size(0)`——不宣告监听地址
  （N42 不设置已确认的外部地址，所以宣告为空），并关闭发现地址缓存（即不再发
  `NewExternalAddrOfPeer`，也不再为按 peer id 的拨号提供地址）。开启时 mDNS 和 Kademlia
  无论是否请求都不启用（`discovery_enabled`）。libp2p identify 原生支持 `hide_listen_addrs`，无需自己过滤。
- `NetworkService::identify_private`（同样从环境读取，测试可用 `set_identify_private` 覆盖）：
  - identify 处理里映射验证者时只用空地址列表调用 `register_peer`（只升级为 trusted，保留静态地址），
    也不把宣告地址写入 Kademlia；
  - mDNS 发现、Kademlia 最近节点结果、`AddKademliaPeer` 命令一律忽略（防御性，传输层已关掉二者）；
  - `RegisterPeer`（即静态对端列表：`N42_TRUSTED_PEERS` 与验证者自动拨号）时用
    `swarm.add_peer_address` 把静态地址交给所有行为，这样 request-response 以 peer id 拨号时只拨静态地址；
  - 重连循环抽成 `reconnect_due_peers()`，开启时每次重连前重新 `add_peer_address`，因为拨号失败会把
    地址从行为缓存里移除。

关闭时行为与之前完全一致（不调用 `add_peer_address`，identify 配置不变）。

考虑过的替代方案：在 `handle_identify_event` 里只过滤地址——不够，identify 缓存和
`NewExternalAddrOfPeer` 在应用层看到事件之前已经把地址交给了 request-response 行为。
第二个测试的变异验证（去掉 `with_cache_size(0)`）证明了这一点：重拨确实打到了第二个监听地址。

## 范围

- 共识/区块直连通道（`consensus_direct`、`block_direct`、`tx_forward`、各 gov5 request-response）
  都是同一个 swarm 上的 request-response 行为，被上面的措施覆盖。interop observer/participant swarm
  走同一个 `build_swarm_with_transports`，同样覆盖。
- StarHub 是手机用的独立 QUIC 服务端，只接受入站连接、不拨节点，不在本次范围内。
- 入站连接不受影响：若对端自己没有经代理拨号，本节点仍会接受它的直连。代理要生效，
  所有成员都要配置代理地址（且建议都开启该开关）。
- request-response 在**已连接**时还会把现有连接的远端地址作为候选，这只在连接存在时成立，
  而每对端连接数上限为 1，因此不会产生新的直连。

## 测试

`crates/n42-network/src/service.rs`，进程内两个 swarm：B 在两个 QUIC 地址上监听，A（`NetworkService`）
只配置 B 的第一个地址；identify 完成后 B 两次断开连接，第一次 A 通过 `tx_forward.send_request`
按 peer id 重拨，第二次跳过退避强制重连；在 B 端记录每次入站连接的本地地址。

- `identify_private_dials_only_static_addresses`（A、B 都开启）：B 宣告的地址为空，A 的重连地址只有
  静态地址，两次重拨都只到达第一个地址。
- `identify_private_ignores_announced_addresses`（只有 A 开启）：B 仍宣告两个地址，A 忽略，
  两次重拨都只到达第一个地址。
- `identify_default_still_learns_announced_addresses`（都关闭）：B 宣告两个地址，A 的重连地址被替换
  为宣告列表——原行为不变。
- `transport::tests::identify_private_is_off_unless_asked`、
  `identify_private_hides_listen_addrs_and_disables_discovery`：环境值解析，identify 配置
  `hide_listen_addrs`/`cache_size == 0`，mDNS/Kademlia 被关闭。

变异验证：去掉 identify 处理里的抑制，第二个测试在重连地址断言失败；去掉 `with_cache_size(0)`，
第二个测试连续三次在"A 拨了非静态地址"断言失败（重拨到达了第二个监听地址）。

`cargo test -p n42-network --lib`：284 通过、1 忽略；`cargo clippy -p n42-network -p n42-node-bin --all-targets -- -D warnings` 通过。

## 后续

- 混合轮次在每个 n42-26 成员上设置 `N42_H2_IDENTIFY_PRIVATE=1`，并让 `N42_TRUSTED_PEERS` 指向代理地址。
