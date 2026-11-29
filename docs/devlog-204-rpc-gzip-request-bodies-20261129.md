# devlog-204 RPC 默认接受 gzip/deflate 请求体（Blockscout v12）

## 背景

Blockscout v12 对 JSON-RPC 请求体做 gzip 压缩（`Content-Encoding: gzip`）。reth v2.11 有 `--http.decompression`，
但默认关闭；未开启时节点把压缩体当 JSON 解析，返回 `-32700 Parse error`（实测 12a24e8 节点）。n42-rs 在其二进制里
默认 gzip,deflate。

## 设计

- 在 `main()` 的 RPC 全局默认值上加 `with_http_decompression_algorithms(Some(["gzip","deflate"]))`，
  与 n42-rs 一致；运营方仍可用 `--http.decompression` 覆盖。只影响请求体解码，不改变响应压缩。
- 不默认 zstd/br：Blockscout 只用 gzip，范围与 n42-rs 对齐即可。

## 验证

- `scripts/verify-blockscout-rpc.sh` 新增 "Request encoding" 一项：gzip 压缩的 `eth_blockNumber` 必须返回 result。
- 本分支 release 二进制单节点（测试链 4242）：该项 PASS；旧二进制返回 Parse error。
- clippy `-D warnings` 通过。

## 后续

- 浏览器 trace 性能：先用 n42-rs 的 explorer-load.py 测量，再决定缓存方案。
