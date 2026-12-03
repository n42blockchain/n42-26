//! B15 (AM2): the size `hotstuff.maxBlockBytes` bounds on Profile 1, for the
//! vote and for import alike: the length of the block's canonical gov5 wire
//! encoding, `[header, transactions, verifiers, rewards]`, the bytes that are
//! gossiped and whose header hash is voted on. Never an internal normalised
//! form (reth's `Block::rlp_length` counts the alloy header, the ommers list
//! and gwei withdrawals with indexes).
//!
//! Each transaction is an RLP string of its EIP-2718 envelope (a legacy
//! transaction's list included), the verifier list is empty on Profile 1 and
//! there is no fifth element (a block with either does not decode on
//! Profile 1), and each reward is `[address, amount in wei]`.

use alloy_primitives::{B256, Bytes};
use alloy_rlp::Encodable;

use crate::gov5_rewards::{Gov5Reward, gov5_withdrawals_to_rewards};

fn list_length(payload: usize) -> usize {
    alloy_rlp::length_of_length(payload) + payload
}

fn string_length(payload: &[u8]) -> usize {
    match payload {
        [byte] if *byte < 0x80 => 1,
        _ => alloy_rlp::length_of_length(payload.len()) + payload.len(),
    }
}

/// The wire length of a Profile-1 block whose header encodes to
/// `header_rlp_length` bytes, carrying the transactions whose EIP-2718
/// envelopes are `transactions` and the `rewards`.
pub fn profile1_block_wire_length(
    header_rlp_length: usize,
    transactions: &[Bytes],
    rewards: &[Gov5Reward],
) -> usize {
    profile1_block_wire_length_of(
        header_rlp_length,
        transactions.iter().map(|tx| string_length(tx)),
        rewards,
    )
}

/// [`profile1_block_wire_length`] from each transaction's encoded wire item
/// length (its envelope as an RLP string).
pub fn profile1_block_wire_length_of(
    header_rlp_length: usize,
    transaction_items: impl IntoIterator<Item = usize>,
    rewards: &[Gov5Reward],
) -> usize {
    let transactions: usize = transaction_items.into_iter().sum();
    let rewards: usize = rewards
        .iter()
        .map(|reward| list_length(reward.address.length() + reward.amount.length()))
        .sum();
    list_length(
        header_rlp_length + list_length(transactions) + list_length(0) + list_length(rewards),
    )
}

/// The wire length of the Profile-1 block import holds: the header as its
/// native gov5 encoding (the remembered bytes when this node admitted them,
/// otherwise the 24-element encoding of the same fields, whose length does
/// not depend on the registry root), the transactions as RLP strings of
/// their envelopes, and the withdrawals as the rewards they carry.
pub fn profile1_sealed_block_wire_length(
    block: &reth_primitives_traits::SealedBlock<n42_tx_types::Block>,
) -> usize {
    use alloy_eips::eip2718::Encodable2718 as _;
    let header_rlp_length = crate::gov5_native_header::gov5_native_header_rlp(&block.hash())
        .filter(|raw| alloy_primitives::keccak256(raw) == block.hash())
        .map(|raw| raw.len())
        .unwrap_or_else(|| {
            n42_chainspec::profile1::Profile1Header {
                header: block.header().clone(),
                mobile_registry_root: B256::ZERO,
            }
            .encode()
            .len()
        });
    let transactions = block.body().transactions.iter().map(|tx| {
        let length = tx.encode_2718_len();
        if length == 1 {
            string_length(&tx.encoded_2718())
        } else {
            alloy_rlp::length_of_length(length) + length
        }
    });
    let rewards = gov5_withdrawals_to_rewards(
        block
            .body()
            .withdrawals
            .as_ref()
            .map_or(&[][..], |withdrawals| withdrawals.as_slice()),
    );
    profile1_block_wire_length_of(header_rlp_length, transactions, &rewards)
}
