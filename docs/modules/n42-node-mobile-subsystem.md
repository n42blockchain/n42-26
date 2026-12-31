# `n42-node` Subsystem: Mobile Verification

## Scope

This document covers:

- `mobile_bridge.rs`
- `mobile_packet.rs`
- `packet_builder.rs`
- `attestation_store.rs`

## Runtime goal

The mobile subsystem turns committed blocks into a secondary verification stream performed by phone verifiers.

It has four stages:

1. packet generation
2. packet delivery
3. receipt aggregation
4. durable attestation and reward emission

## Structural view

```mermaid
flowchart LR
    A["Committed block"] --> C["mobile_packet.rs"]
    C --> D["StarHub"]
    D --> E["mobile_bridge.rs"]
    E --> F["ReceiptAggregator"]
    E --> G["AttestationBuilder"]
    E --> H["AttestationStore"]
    E --> I["Reward manager feed"]
```

## File-by-file responsibilities

### `packet_builder.rs`

Builds the keyed `VerificationPacket` (V1) of a block from the witness that
`n42_execution::execute_block_full` collects: every account, slot and code the
block read, with the values before the block. Phones can still verify this form
(`verify_block`), but the running node does not send it; it sends the ordered
read log of `mobile_packet.rs`. `tests/stream_v2_pipeline.rs` collects, encodes
and verifies both forms of the same blocks.

An account that the block changes without reading it, such as the receiver of a
reward, is in the state diff but not in the witness. A phone can still check
such a block: it executes the transactions and compares the receipts root, and
rewards are paid after the last transaction. An account that a transaction reads
is in the witness. The phone doesn't check the reward itself or the state root;
neither packet carries the block's withdrawals.

### `mobile_packet.rs`

Collects the `StreamPacket` (V2) that phones receive, and broadcasts it.

Responsibilities include:

- retry policy
- cache-aware packet generation
- message size and failure handling

### `mobile_bridge.rs`

This is the policy core of the mobile verification plane.

Key duties:

- maintain connected verifier sessions
- authorize/deauthorize runtime verifier identities
- subscribe to committed-block notifications
- register tracked blocks
- verify receipt signatures
- aggregate valid receipts and detect invalid receipt divergence
- finalize aggregate attestation
- emit reward credits

### `attestation_store.rs`

Durable record of:

- verifier registry
- aggregate attestations
- reward points/statistics

## Receipt processing flow

```mermaid
sequenceDiagram
    participant Hub as StarHub
    participant Bridge as MobileVerificationBridge
    participant Agg as ReceiptAggregator
    participant Builder as AttestationBuilder
    participant Store as AttestationStore

    Hub->>Bridge: PhoneConnected / ReceiptReceived / PhoneDisconnected
    Bridge->>Bridge: authorize or deauthorize verifier
    Bridge->>Agg: process_receipt()
    Bridge->>Builder: add valid receipt when expected root available
    Agg-->>Bridge: threshold crossed?
    Bridge->>Store: record aggregate attestation
```

## High-value invariants

- handshake identity and receipt identity are the same verifier
- only tracked blocks count toward threshold
- duplicate verifier receipts do not increase count
- invalid receipt roots do not create rewards
- reward emission occurs only after aggregate finalization
- disconnect removes runtime authorization

## Audit focus

- session lifecycle reliability
- stale authorization state
- untracked-block receipt handling
- reward double-count risk
- aggregate bitfield correctness
