# Devlog 334: dependencies and Rust 1.101.0 (2026-12-31)

One round for `main` on top of 974ade72: `cargo update` within the ranges (e30467c2) and Rust 1.101.0 (feee4e5d).
Nothing here changes a database or wire format, a consensus answer or a default.

## Decisions

- **reth stays.** v2.12.1 (749867fe) is upstream's newest release on this day. All 28 patches apply to it and each still
  changes it, so none is contained in it and none is dropped.
- **vendor/ stays.** crates.io has no evm2 or evm2-inspectors above 1.0.0 and no proptest-arbitrary-interop above 0.1.0.
- **No version changes** of blst, c-kzg, secp256k1, curve25519-dalek, evm2 or libp2p. alloy 2.10.0 names transport fixes only.
- The minimum Rust version stays 1.100; only the pinned toolchain moves.

## From -> to

| Package | From | To |
|---|---|---|
| Rust toolchain | 1.100.0 | 1.101.0 |
| alloy, 29 crates | 2.9.1 | 2.10.0 |
| async-compression | 0.4.55 | 0.4.57 |
| auto_impl | 1.4.0 | 1.5.0 |
| bitflags | 2.13.2 | 2.13.4 |
| compression-codecs | 0.4.50 | 0.4.52 |
| data-encoding | 2.11.1 | 2.12.0 |
| data-encoding-macro | 0.1.21 | 0.1.22 |
| data-encoding-macro-internal | 0.1.19 | 0.1.20 |
| enum-ordinalize | 4.4.2 | 4.4.3 |
| enum-ordinalize-derive | 4.4.2 | 4.4.3 |
| ethereum_serde_utils | 0.8.1 | 0.8.2 |
| flate2 | 1.1.11 | 1.2.0 |
| hyper-util | 0.1.22 | 0.1.23 |
| kasuari | 0.4.15 | 0.4.16 |
| lru | 0.19.2 | 0.19.3 |
| num_enum | 0.7.6 | 0.7.7 |
| num_enum_derive | 0.7.6 | 0.7.7 |
| proc-macro2 | 1.0.112 | 1.0.113 |
| reqwest | 0.13.5 | 0.13.6 |
| serde_json | 1.0.157 | 1.0.158 |
| syn | 3.0.10 | 3.0.14 |
| thiserror | 2.0.24 | 2.0.28 |
| thiserror-impl | 2.0.24 | 2.0.28 |
| tokio | 1.55.0 | 1.55.1 |
| uuid | 1.30.0 | 1.30.1 |

New in the graph: tower-http 0.7.1 (reqwest 0.13.6).

New in `Cargo.lock` only: sirocco 0.4.3 and adler32furious 0.1.2, the optional backend behind flate2's feature `sirocco`.
No build contains them (`cargo tree --all-features --target all`); flate2 1.2.0 still runs on miniz_oxide. Both packages are
ten weeks old and have one owner, so that feature stays off.

## What stays behind, and why

| Package | Stays | Newest | Reason |
|---|---|---|---|
| bincode | 1.3.3 | 3.0.0 | the bytes of consensus, network and snapshots; a change is a wire migration |
| metrics, metrics-util | 0.24.6, 0.20.4 | 0.25.1, 0.21.0 | reth v2.12.1 uses 0.24; two versions would mean two recorders |
| sp1-sdk (feature `sp1`, off) | 4.2.1 | 6.10.0 | another proof format; guest and verifying key would have to move together |
| rand_core (n42-tx-types) | 0.6.4 | 0.10.1 | the trait elliptic-curve 0.13 and merlin take |
| proptest | 1.11.0 | 1.12.0 | reth-primitives-traits 0.9.0 asks for < 1.12 |
| proc-macro-error3, -attr3 | 3.1.1 | 3.2.0 | alloy-sol-macro 1.8.1 asks for <= 3.1.1 |
| generic-array | 0.14.7 | 0.14.9 | crypto-common 0.1.7 pins it |
| wasm-bindgen family, js-sys, web-sys, futures-timer | | | pin each other; wasm only, except futures-timer, which 3.0.4 ties to them |

`eth-cl` keeps the lock file that belongs to Lighthouse v9.0.0.

## Problems

Clippy 1.101.0 has two new findings, both in `n42-stress`: `extend(drain(..))` became `append`, and a needless
`as_slice` went.

## State

- Done: clippy over all targets with 1.100.0 (after the update) and 1.101.0; tests of n42-primitives, n42-tx-types,
  n42-consensus, n42-network, n42-execution and n42-stress.
- Done on 928a551c: the full CI (consensus and PQ vectors, EEST in-process), and one member of the new build beside six of
  974ade72 on a throwaway chain: back on its old database, it proposed 16 blocks; 241 blocks and all receipts equal.
- Not covered: a fresh sync of the new build, and other clients beside it.

# Second round (2027-01-02)

`cargo update` within the ranges (d460b8c0), `Cargo.lock` only. Rust stays 1.101.0, the newest stable release; reth stays
v2.12.1, still upstream's newest release.

| Package | From | To |
|---|---|---|
| adler32furious | 0.1.2 | 0.1.3 |
| anyhow | 1.0.105 | 1.0.106 |
| async-compression | 0.4.57 | 0.4.59 |
| async-trait | 0.1.95 | 0.1.96 |
| brotli-decompressor | 6.4.2 | 6.4.3 |
| cc | 1.16.0 | 1.17.0 |
| compression-codecs | 0.4.52 | 0.4.53 |
| ethereum_ssz | 0.10.4 | 0.10.5 |
| ethereum_ssz_derive | 0.10.4 | 0.10.5 |
| find-msvc-tools | 0.1.18 | 0.1.19 |
| inotify-sys | 0.1.8 | 0.1.9 |
| jiff | 1.1.1 | 1.2.0 |
| jiff-core | 1.1.1 | 1.1.2 |
| jiff-static | 1.1.1 | 1.2.0 |
| jiff-tzdb | 1.0.0 | 1.0.1 |
| lru | 0.19.3 | 0.19.4 |
| ryu | 1.0.23 | 1.0.24 |
| smallvec | 1.16.7 | 1.16.8 |
| syn | 3.0.14 | 3.0.15 |
| thiserror | 2.0.28 | 2.0.31 |
| thiserror-impl | 2.0.28 | 2.0.31 |
| tree_hash | 0.12.1 | 0.12.2 |
| tree_hash_derive | 0.12.1 | 0.12.2 |

- **ethereum_ssz, tree_hash**: both add progressive bit lists and compatible unions (EIP-8016). By their sources the types we
  use keep their encoding and hash. A bit list is encoded without a copy, and the memory reserved ahead for a decoded list is
  at most 1 MiB; longer lists decode as before.
- **adler32furious** moves in the lock file only; flate2's feature `sirocco` stays off.
- metrics and bincode stay for the reasons above.
