# fused-ops-v1 (gov5), run by n42-26: provenance

Provenance: gov5's `TestProfile1FusedOpsVectors`
(`go test -tags nosqlite,noboltdb ./internal -run TestProfile1FusedOpsVectors`), delivered to the
coordinator's audit notes as `/data/n42-build/audit-notes/devnet/fused-ops-v1/` on 2026-12-06.
`fused_ops_vectors.json`, `README.md` and `SHA256SUMS` are byte-exact copies of that delivery (gov5's
README as updated on 2026-12-06 to state that `contractAddress` is the sender+nonce address for every
creation transaction, failed ones included):

- `fused_ops_vectors.json` SHA-256 `6e3e685b41792713ad8f1cd776113518724cabd9cab9db3c0c65fb34ba4e40da`;
- `README.md` SHA-256 `ca2e3d04835670fc90c358fb24503d4640fd1f5236c942d3d502131673a7db2a`.

`SHA256SUMS` (gov5's) lists both. Do not edit these three files; a new gov5 version goes in as a new file.
This file (`PROVENANCE.md`) is n42-26's.

What it pins: gov5 runs legacy code through a cached view in which PUSH1/PUSH2 + JUMP/JUMPI with a constant
JUMPDEST become synthetic opcodes 0x0c-0x0f (and real 0x0c-0x0f bytes become 0x21); none of that may be
observable. n42-26 (evm2) has no such fusion, so for n42-26 the file is a plain Profile-1 conformance block:
opcodes 0x0c-0x0f and 0x21, jumps into push data, stack edges, EIP-8024 DUPN/SWAPN immediates, EIP-7702
delegation, CREATE/CREATE2 initcode, 77 gas sweeps (2,710 points); 36 contracts, 152 transactions, 2,799
QMDB writes.

Test: `crates/n42-node/tests/profile1_fused_ops_vectors.rs` executes the block on gov5's standard genesis
(`../profile1/gov5/V10/standard_genesis.json`) plus the file's `allocAdditions` with `N42EvmConfig`, the A8
rewards as withdrawals, as the node imports a Profile-1 block, and compares the genesis hash (= the header's
`parentHash`) and genesis QMDB root, every transaction's status, gas used, cumulative gas, return data, logs
and `contractAddress`, the block's gas used, receipts root, QMDB write set and state root, and every sweep
point (decoded from the driver contract's storage).

`contractAddress`: the file gives one for every creation transaction, including the failing tx 60, as
receipts do (sender and nonce, whatever the status; geth and reth RPC alike; gov5's README says so). evm2's own result names no
address for a failed creation, so the test derives `contractAddress` from sender and nonce and checks it
equals evm2's created address when the creation succeeds.

Result on n42-26 (2026-12-06): every field equal; receiptsRoot
`0x8ecf97475ed9ffb3b26d86616997eb806733c59adb28afa6e9621ac1df7726b2`, gasUsed 280,574,460, qmdbStateRoot
`0x0b8d864bf62c93c901bc94602d08a365819b99647e329d143445c5df467578e1`.
