//! Profile 1 (B15, AM2) at import: `N42Consensus::validate_block_pre_execution`
//! takes a block of exactly `hotstuff.maxBlockBytes` (64 MiB) on the wire and
//! refuses one of a byte more with `BlockTooLarge`. Both blocks are right in all
//! else that this check looks at.
//!
//! This file installs the process-wide Profile-1 configuration of a genesis with
//! that bound, so it is its own test binary. One block is held at a time.

use alloy_consensus::{BlockBody, proofs::calculate_transaction_root};
use alloy_eips::eip2718::Decodable2718;
use alloy_primitives::{Bytes, keccak256};
use alloy_rlp::Encodable;
use n42_chainspec::profile1::{
    N42Profile, Profile1Header, install_n42_profile, install_profile1_config, profile1_chain_spec,
};
use n42_consensus::{
    N42Consensus, N42HeaderProfile, gov5_dev_reward_withdrawals, gov5_native_rewards_root,
    gov5_withdrawals_to_rewards, profile1_sealed_block_wire_length,
};
use n42_tx_types::{Block, N42TxEnvelope};
use reth_consensus::{Consensus, ConsensusError};
use reth_primitives_traits::SealedBlock;
use serde_json::Value;
use std::sync::Arc;

const BOUND: usize = 67_108_864;

fn testdata(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../n42-chainspec/testdata/profile1/V1")
        .join(name);
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// A legacy transaction with `data` bytes of calldata.
fn transaction(data: usize) -> N42TxEnvelope {
    let mut payload = vec![0x80; 5];
    Bytes::from(vec![0x5a; data]).encode(&mut payload);
    payload.extend([0x1b, 0x01, 0x01]);
    let mut raw = Vec::new();
    alloy_rlp::Header {
        list: true,
        payload_length: payload.len(),
    }
    .encode(&mut raw);
    raw.extend(payload);
    N42TxEnvelope::decode_2718(&mut raw.as_slice()).unwrap()
}

#[test]
fn a_block_of_max_block_bytes_is_taken_and_one_of_a_byte_more_refused() {
    let genesis = testdata("genesis_8s.json");
    let (spec, config, _) = profile1_chain_spec(&genesis).unwrap();
    assert_eq!(config.max_block_bytes, BOUND as u64);
    install_n42_profile(Some(N42Profile::Profile1)).unwrap();
    assert!(install_profile1_config(config));

    let raw = testdata("header_profile_v1.json");
    let raw = raw["headers"][0]["rlp"].as_str().unwrap();
    let raw = hex::decode(raw.trim_start_matches("0x")).unwrap();
    let header = Profile1Header::decode(&raw).unwrap();
    let withdrawals =
        gov5_dev_reward_withdrawals(&spec.genesis, header.header.beneficiary).unwrap();
    let rewards_root = gov5_native_rewards_root(&gov5_withdrawals_to_rewards(&withdrawals));
    let consensus = N42Consensus::new(Arc::new(spec)).with_header_profile(N42HeaderProfile::Gov5H2);

    let block = |data: usize| {
        let transactions = vec![transaction(data)];
        let mut header = header.clone();
        header.header.transactions_root = calculate_transaction_root(&transactions);
        header.header.withdrawals_root = Some(rewards_root);
        let hash = keccak256(header.encode());
        let body = BlockBody {
            transactions,
            ommers: Vec::new(),
            withdrawals: Some(withdrawals.clone().into()),
        };
        let header = header.header;
        SealedBlock::new_unchecked(Block { header, body }, hash)
    };
    // From 2^24 bytes of data on every length around it takes four bytes.
    let data = BOUND - 4096;
    let data = data + BOUND - profile1_sealed_block_wire_length(&block(data));
    {
        let largest = block(data);
        assert_eq!(profile1_sealed_block_wire_length(&largest), BOUND);
        consensus.validate_block_pre_execution(&largest).unwrap();
    }
    let larger = block(data + 1);
    let refused = consensus.validate_block_pre_execution(&larger);
    assert!(
        matches!(
            refused,
            Err(ConsensusError::BlockTooLarge { rlp_length, max_rlp_length })
                if (rlp_length, max_rlp_length) == (BOUND + 1, BOUND)
        ),
        "{refused:?}"
    );
}
