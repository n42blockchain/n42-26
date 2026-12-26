# 319 — a burst of transactions reaches every member; limits hold for RPC (2026-12-26)

Two changes in `crates/n42-node/src/pool.rs` (`idc_pool_config`):

- The listener that names new pending transactions to the bridge has room for as many hashes as the pending pool has
  transactions. The bridge broadcasts what the listener names.
- On Profile 1 a transaction from RPC is held to the limits of one from the network: the count per sender (16,384) and
  the eviction by price. The fee cap for RPC transactions is unchanged.

Measured with seven members, 1 s slots, block gas limit 480M, everything sent to one member:

- 20,000 transfers of 200 senders and 200 transactions of 100 KB of 20 senders: all known at the other six after 6 s.
- One sender with 2,600 transactions of 120 KB (312 MB): each pending pool stayed at its 200 MB, blocks came at most 1.4 s
  apart, no view timed out, and 20 other senders at the same price were mined within 24 s.

Tests: `a_burst_names_every_transaction_to_the_bridge`, `the_limit_per_sender_holds_for_local_transactions`.
