// Copyright (c) 2017-2025 N42 Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Public vectors produced independently by the wallet (`PQClean`) and Go client.
use alloy_eips::eip2718::{Decodable2718, Encodable2718};
use alloy_primitives::{Address, B256, Bytes, U256};
use n42_tx_types::FalconTx;

fn vector(json: &str) -> (FalconTx, Vec<u8>) {
    let v: serde_json::Value = serde_json::from_str(json).unwrap();
    let raw = hex::decode(
        v["rawTransaction"]
            .as_str()
            .unwrap()
            .trim_start_matches("0x"),
    )
    .unwrap();
    let tx = FalconTx::decode_2718_exact(&raw).unwrap();
    let sender: Address = v["sender"].as_str().unwrap().parse().unwrap();
    let digest: B256 = v["signingHash"].as_str().unwrap().parse().unwrap();
    assert_eq!(tx.tx().signing_hash(), digest);
    assert_eq!(tx.verify().unwrap(), sender);
    assert_eq!(tx.encoded_2718(), raw);
    (tx, raw)
}

#[test]
fn signature_binds_payment_and_rejects_other_modes() {
    vector(include_str!("testdata/falcon512_go_v1.json"));
    let (valid, raw) = vector(include_str!("testdata/falcon512_wallet_v1.json"));
    for case in 0..8 {
        let mut tx = valid.tx().clone();
        match case {
            0 => tx.chain_id += 1,
            1 => tx.nonce += 1,
            2 => tx.value += U256::from(1),
            3 => tx.to = Address::with_last_byte(1),
            4 => tx.pubkey_mode = 1,
            5 => tx.alg_type = 1,
            6 => tx.pubkey = Bytes::from(vec![0; 897]),
            _ => tx.max_fee_per_gas += 1,
        }
        assert!(
            FalconTx::new(tx, valid.signature().clone())
                .verify()
                .is_err()
        );
    }
    let mut trailing = raw.clone();
    trailing.push(0);
    assert!(FalconTx::decode_2718_exact(&trailing).is_err());
    for len in [0, 32, 665, 667, 690] {
        assert!(
            FalconTx::new(valid.tx().clone(), Bytes::from(vec![0; len]))
                .verify()
                .is_err()
        );
    }
    let mut bad = raw;
    *bad.last_mut().unwrap() ^= 1;
    assert!(FalconTx::decode_2718_exact(&bad).unwrap().verify().is_err());
}

/// The shared vector of good and malformed signatures and keys, a signature
/// of another length and a coefficient above 2,047 among them, against the
/// check this node makes: the shape first, then the library.
#[test]
fn malformed_signatures_and_keys_get_the_shared_verdict() {
    let cases: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("testdata/falcon512_verify.json")).unwrap();
    assert_eq!(cases.len(), 43);
    for case in cases {
        let field = |name: &str| hex::decode(case[name].as_str().unwrap()).unwrap();
        let verdict = n42_tx_types::falcon::verify_signature(
            &field("publicKey"),
            &field("message"),
            &field("signature"),
        );
        assert_eq!(
            verdict.is_ok(),
            case["valid"].as_bool().unwrap(),
            "{}",
            case["name"]
        );
    }
}

/// The envelope carries the transaction through its wire form, the database
/// and JSON, recovers the checked sender, and executes it as type 0x02.
#[test]
fn the_envelope_carries_a_falcon_transaction() {
    use alloy_consensus::transaction::SignerRecoverable;
    use alloy_eips::Typed2718;
    use n42_tx_types::{N42PooledTxEnvelope, N42TxEnvelope, N42TxType};
    use reth_codecs::Compact;

    let (tx, raw) = vector(include_str!("testdata/falcon512_wallet_v1.json"));
    let envelope = N42TxEnvelope::decode_2718_exact(&raw).unwrap();
    assert_eq!(envelope, N42TxEnvelope::Falcon(tx.clone()));
    assert_eq!(envelope.ty(), 0x05);
    assert_eq!(envelope.encoded_2718(), raw);
    assert_eq!(envelope.recover_signer().unwrap(), tx.sender());
    let pooled = N42PooledTxEnvelope::decode_2718_exact(&raw).unwrap();
    assert_eq!(N42TxEnvelope::from(pooled), envelope);

    let mut stored = Vec::new();
    let len = envelope.to_compact(&mut stored);
    stored.push(0xaa);
    let (back, rest) = N42TxEnvelope::from_compact(&stored, len);
    assert_eq!((back, rest), (envelope.clone(), &[0xaa][..]));
    let mut stored = Vec::new();
    let identifier = N42TxType::Falcon.to_compact(&mut stored);
    let (ty, rest) = N42TxType::from_compact(&stored, identifier);
    assert_eq!((ty, rest), (N42TxType::Falcon, &[][..]));

    let json = serde_json::to_value(&envelope).unwrap();
    assert_eq!(json["type"], "0x5");
    assert_eq!(json["algType"], "0x0");
    assert_eq!(json["pubkeyMode"], "0x0");
    assert_eq!(json["gas"], format!("{:#x}", tx.tx().gas_limit));
    assert!(json.get("gasLimit").is_none() && json.get("r").is_none());
    assert_eq!(json["signature"], tx.signature().to_string());
    assert_eq!(
        serde_json::from_value::<N42TxEnvelope>(json).unwrap(),
        envelope
    );

    let evm2::ethereum::TxEnvelope::Eip1559(executed) = envelope.clone().into() else {
        panic!("a 0x05 transaction executes as EIP-1559")
    };
    assert_eq!(executed.nonce, tx.tx().nonce);
    assert_eq!(executed.value, tx.tx().value);
    assert_eq!(executed.gas_limit, tx.tx().gas_limit);
    assert_eq!(
        n42_tx_types::execution::evm_tx_of(&envelope),
        envelope.into()
    );

    // One changed bit of the signature: no sender.
    let mut bad = raw;
    *bad.last_mut().unwrap() ^= 1;
    assert!(
        N42TxEnvelope::decode_2718_exact(&bad)
            .unwrap()
            .recover_signer()
            .is_err()
    );
}
