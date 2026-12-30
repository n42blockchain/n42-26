# devlog-332: blocks as coded shards (bench, U1-B form)

Branch `perf/n42-26-coded-blocks`. Bench only: off by default, refused on Profile 1
and without `N42_BENCH_UNSAFE=1`. What a vote needs is unchanged: a voter votes only
with the whole block, checked and synced, as in U1-B (devlog-331).

## 1. Design

In U1-B the leader pushes the whole block to each of the six voters, so its line
carries six copies. Here it cuts the block into frames of 4 MiB and codes each frame
into six shards, any four of which rebuild it (Reed-Solomon over GF(2^8), 4 + 2).
Voter `p` gets the shard of place `p` (places follow from the seats alone, the leader
left out) and passes it on to the other five. The leader sends 1.5 copies and each
voter 1.25.

Considered and left out:
- Voting on one's own shard (any three rebuild): it changes the rule of consensus.
- Frames sent while the block is still being built: a separate step.
- KZG commitments: one Merkle root does what is needed here.

Library: `rustfs-erasure-codec` pinned to `=9.3.0`, default features off, only the
SIMD tables (`simd-ssse3`, `simd-avx2`, `simd-gfni`). It needs `smallvec` 2, and so
Rust 1.100: the branch uses 1.100.0 like main.

## 2. A leader that cheats with the shards

- The leader signs one head: tag, chain, view, block hash, blake3 and length of the
  envelope, frame count, 4 and 6, and one Merkle root over the shard hashes of all
  frames. The tree has two levels: the six hashes of a frame are carried in every
  shard of it, and the frames' nodes form the tree.
- A shard proves its frame under the root and its hash among the six.
- Whoever rebuilds a frame computes the two missing shards and compares their hashes
  with the signed ones. So every choice of four shards comes to the same verdict.
  Then the whole envelope is compared with its signed blake3.
- A mismatch marks the ROOT bad, never the block hash. A shard that doesn't fit its
  root is the fault of the member that brought it, and that member's shards are not
  taken again in the view. Nobody is disconnected for a bad shard.
- At most two roots a view, both signatures logged (`N42_CODED_TWO_ROOTS`).
- Whoever rebuilds a frame without its own shard makes it and sends it on.

## 3. Missing shards

150 ms after the last shard of a view, missing frames are asked for: the leader
first, then the other members in seat order, at most three rounds. Answers come
only from members that were asked, and one member gets each place of a frame once.

Bounds: four views ahead, a block per root; all shards kept at most 512 MiB a
member. The farthest view goes first; the current view's first root is never
pushed out by another.

## 4. Rate for the comparison

`N42_BLOCK_DIRECT_MBIT` holds a member's block bytes on the direct block lane at a
rate: one bucket out and one in per member, shared by all its streams, alike for
full copies and shards. Feed, votes, QUIC overhead and loss are not in it, and
latency is loopback's.

## 5. Implementation

- `crates/n42-consensus-service/src/coded.rs`: coding, checks, requests; a thread
  of its own between the network and the node. A rebuilt block enters as a pushed
  block does.
- `crates/n42-network/src/coded_block_tag.rs`: the two tags; the network service
  doesn't de-duplicate coded messages by content.
- `crates/n42-network/src/block_direct.rs`: the held rate.
- `execution_bridge.rs`: the leader sends shards in place of the direct copies.
- Bench faults per member: `N42_CODED_FAULT=silent|garbage|mix`.
- Log lines `N42_CODED_ON / SENT / WHOLE / ASK / ANSWER / REFUSED / TWO_ROOTS`;
  counters `n42_coded_*`.

## 6. Tests

`cargo test -p n42-consensus-service --lib coded`, 12 tests. Among them:
- any four shards rebuild the block;
- made-up shards are refused by every choice of four;
- two members that send garbage don't stop the block;
- two roots of a view are kept and a third refused;
- old views, a huge frame count and lengths that don't fit are refused;
- a leader that gives shards to three members only, one of them bad: all honest
  members have the block or none.

Each of the 21 checks in `coded.rs` was switched off once in a copy, and the test
run was red each time. Two checks first stayed green (the block size limit and the
own shard made after a rebuild); a test was added for each.

## 7. Problems met

- `smallvec` 2 needs Rust 1.100: the branch moved from 1.97.1 to 1.100.0.
- The profiling build of the node needs more than 16 GB at the link step.
- On a shared host the functional runs use their own ports.

## 8. State and next steps

- [x] Form, tests, the cheating leader, the held rate.
- [x] Functional runs with seven members: blocks arrive with two members silent and
      with two sending garbage; a leader that mixes encodings is refused by all, and
      no block follows.
- [ ] Measured legs: full copies and shards at 1 Gbit/s and without a limit.
- [ ] If the shards are slower without a limit: the coding of the whole block comes
      before the first shard (one thread hashes the whole envelope).
