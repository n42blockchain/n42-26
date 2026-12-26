# 318 — the tables of precompile 0x0a are built at the start (2026-12-26)

The point-evaluation precompile (0x0a) builds its tables at the first call in a process, which takes about two seconds.

The node verifies one proof at its start (`n42_execution::build_kzg_tables`: the zero polynomial, commitment and proof
at infinity), on a thread beside the rest of the start, and waits for it before the consensus engine takes its first
message. It goes through evm2's own `crypto()`, so it builds what a block uses. A failure is a warning only: the first
call then builds the tables.

Test: `crates/n42-node/tests/kzg_tables_at_start.rs`, a process of its own: after the start the first call of the precompile
takes less than 0.2 s.
