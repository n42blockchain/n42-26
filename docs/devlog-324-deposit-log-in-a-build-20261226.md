# devlog-324: a malformed deposit log in a build, and accounts with only storage (2026-12-26)

## What it does
- EIP-6110: a block with a log of the deposit contract that is no canonical `DepositEvent` is invalid. The executor decodes
  these logs at the end of a block, for the whole block. Both payload builders now ask before they commit a transaction: if its
  logs would be refused, it is left out, its sender's later ones with it, and the block is built from the rest.
- The transaction goes out of the pool. Its hash is remembered (1,024, the oldest goes first), so that it isn't run again when it comes back.
- The start of a Profile-1 node names each genesis account with storage, nonce 0 and no code. Nothing more is refused than before.

## Decisions
- The question goes to evm2's own decoder (`block_requests_from_receipts` over one receipt), so a build and an import can't differ.
  No change in evm2 or reth: `execute_transaction_with_commit_condition` is there.
- Only a transaction with a log of the contract pays for the decode. Active when the spec of the build's environment has Prague,
  which the native rules can raise above the chain spec's, with the chain's deposit contract.
- The parallel part of a build takes plain transfers to accounts without code, which give no such log.

## Code
`crates/n42-node/src/deposit_log.rs`; the loops of `native_payload.rs` and `parallel_payload.rs`; `storage_without_code` in
`n42-chainspec::profile1`, called at the start in `bin/n42-node`. Counter `n42_builder_malformed_deposit_log_total`.

## State
Done: tests of both builders (malformed event, another topic, the second build) and of the named accounts. Next: nothing planned here.
