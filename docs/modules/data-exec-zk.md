# Module Deep Dive: Execution and Twig

## Scope

This document groups the data-plane libraries:

- `n42-execution`
- `n42-jmt`

These modules are tightly related even though they are in separate crates.

## Execution stack

```mermaid
flowchart LR
    A["reth payload / block data"] --> B["n42-execution"]
    B --> C["state diff + witness"]
    C --> D["mobile packet path"]
    C --> E["Twig apply_diff"]
```

## `n42-execution`

Main responsibilities:

- EVM config adaptation
- full block execution helpers
- execution witness extraction
- state diff derivation
- read-log support

Key files:

- [`crates/n42-execution/src/executor.rs`](crates/n42-execution/src/executor.rs)
- [`crates/n42-execution/src/witness.rs`](crates/n42-execution/src/witness.rs)
- [`crates/n42-execution/src/state_diff.rs`](crates/n42-execution/src/state_diff.rs)

## `n42-jmt`

Purpose:

- maintain the Twig tree over state
- support proof generation
- support sharded updates for throughput

Key modules:

- `twig.rs`
- `persistent.rs`
- `snapshot.rs`
- `evidence_store.rs`

Primary runtime relationship:

- orchestrator extracts state diffs from committed blocks
- background task applies diffs to `PersistentTwig`
- latest root/version is exposed through RPC

## Cross-subsystem data flow

```mermaid
flowchart TD
    A["Committed block"] --> B["Execution output"]
    B --> C["State diff"]
    C --> D["Twig update"]
    C --> E["Mobile witness/packet path"]
    D --> G["RPC twigRoot / twigProof"]
```

## Risks to track

- divergence between execution result and witness generation
- background Twig lag versus latest committed head
