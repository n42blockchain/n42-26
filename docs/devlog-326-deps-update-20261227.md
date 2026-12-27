# devlog-326: dependency update (2026-12-27)

## Scope

All libraries except reth and evm2, whose move to v2.12.1 / 1.0.0 is a change of its own, so that a
difference in a result can be placed.

## Done

- `cargo update`: 164 packages in the lock file, among them alloy 2.6.1 → 2.9.1, alloy-primitives
  1.7.3 → 1.8.1, tokio 1.55, rustls 0.23.49, curve25519-dalek 5.1.1, sha2 0.11.3, zstd 0.14.6.
- tikv-jemallocator and tikv-jemalloc-sys 0.7 → 0.8 (jemalloc 5.4.0).
- libp2p: the git revision `6348a0be` → the release 0.57.1, in its own commit. The sources of the
  protocols we use are equal except gossipsub, identify and mdns. gossipsub (`behaviour.rs`): a GRAFT for a topic the peer hasn't
  subscribed to is dropped (before: the subscription was recorded), a GRAFT of an outbound peer is
  taken above `mesh_n_high`, a PRUNE for an unknown topic is passed over.
  identify compares the ports before it names a candidate for an external address, an event we don't
  use; mdns answers with the addresses of the interface asked.
  The disconnect of a peer that connected while it was refused (`service/checks.rs`) stays needed.
- rustls 0.23.49 deprecates `ring::default_provider()` for its lack of post-quantum key exchange. The
  provider stays, with `#[allow(deprecated)]` at its five uses: another one changes the handshake
  of the phones and the cross-build of the mobile library.

## Not updated

| Dependency | Now | Newest | Why |
|---|---|---|---|
| bincode | 1.3 | 3.0 | the bytes of consensus messages, the network and snapshots |
| rand_core (n42-tx-types) | 0.6 | 0.10 | merlin's transcript RNG in the 0x50 batch check |
| sp1-sdk, sp1-zkvm | 4 | 6 | another proof circuit; optional, needs a plan of its own |
| metrics, metrics-util | 0.24, 0.20 | 0.25, 0.21 | one recorder in the process, and reth has 0.24 |
| proptest, futures-timer, generic-array, wasm-bindgen, … | | | held by the requirements of other crates |

The guest of `n42-zkproof-guest`, the Android project and the Python scripts are not touched.

## Checked

Full CI (4,252 tests). Seven members under a load of contracts, changed one after the other from main to
this version on their databases, by SIGTERM and by SIGKILL, two of them back again: the blocks and
receipts are the same at all seven. A serial replay of two such chains gives the same roots, receipts
and gas. `callTracer` names a field `regularGasUsed` that was `executionGasUsed` (alloy), with the same value.
