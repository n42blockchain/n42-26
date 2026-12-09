# AM48 step 3: consensus directories written by the cutover pin 675a9448

Captured 2026-12-09 by the step-3 mini-cell
(`/data/n42-build/matrix-n42-26/am48s3cell/cell.sh`): a fresh 4-member Profile-1
test genesis (chain 4386) whose test keys were generated for the cell and deleted
with it, run by `n42-node-pin-675a9448` (sha256 ce226846…d005d9). Member 1 was
stopped and its consensus directory copied byte for byte.

Each case holds only the consensus state files (no key or seed material of any
kind; every file was scanned for the cell's test-key secrets, hex and raw, before
the copy): `consensus_state.json`, `vote_log.bin`, `view_entry.bin`,
`locked_qc.bin`, `timeout_count.bin`, plus `SHA256SUMS`. Execution-side files the
pin also keeps there (block journal, native headers, QMDB branch files) are left out.

| case | how the member stopped |
|------|------------------------|
| `term` | SIGTERM |
| `kill` | SIGKILL |
| `r2` | SIGKILL as soon as `vote_log.bin` recorded CommitVote(29), before Decide(29) was processed (a 0.2 ms poller; checked after the fact: lcvv 29, durable lock QC(29), committed QC 28) |

`tests/am48_pin_fixture.rs` loads every case through this tree's restore paths;
`expected.rs` holds the values. Assertions step 3 changes carry `TODO(AM48 step 3)`.
