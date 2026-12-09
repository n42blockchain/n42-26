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
| `ahead` | the pin's snapshot writes made to fail at view 44 (a directory at `consensus_state.json.tmp`: `File::create` fails, the pin logs "failed to persist" and keeps voting and journalling), SIGKILL once lvv reached 48: snapshot 44, lvv/lcvv 48, tv 45, durable lock QC(48) |

`ahead` was captured by a later run of the same cell (run-20261209T210138Z, case
`ahead` added to `cell.sh` for step 3) on its own fresh test genesis: chain 4386,
genesis block hash 0xf252a755…2a9af1 (the H2-v4 identity the test re-verifies
QC(48) under). The pin persists the snapshot on every view change (AM38 item 9),
so a poller cannot catch the journal ahead of the snapshot in the field; a failed
snapshot write is the path the pin leaves it in. Every file is written by the pin;
the cell only created and removed the directory. Key scan as above.

`tests/am48_pin_fixture.rs` loads every case through this tree's restore paths
and AM48 1.5b; `expected.rs` holds the values. `ahead` is the case where the pin's
restart view (44, the snapshot view) and 1.5b's (49, after the re-verified lock)
differ.
