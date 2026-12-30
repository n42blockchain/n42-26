//! The first bytes of the messages of coded blocks on the block-direct lane.

/// One shard of a block's frame.
pub const SHARD: [u8; 8] = *b"N42CODE1";
/// A voter's request to the leader for the shards it lacks.
pub const ASK: [u8; 8] = *b"N42CASK1";

/// Whether `data` is one of the two, not a block pushed whole.
pub fn is(data: &[u8]) -> bool {
    data.starts_with(&SHARD) || data.starts_with(&ASK)
}
