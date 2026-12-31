//! `#[serde(with = "...")]` for large `Vec<u8>` fields: written and read in one
//! piece. serde takes a plain `Vec<u8>` byte by byte. bincode's bytes are the
//! same either way: the length as `u64`, then the bytes.
//!
//! Decode these types from a slice only, never with `deserialize_from`: a slice
//! refuses a false length before any room is taken for it.

use alloy_primitives::Bytes;
use serde::{Deserialize, Deserializer, Serializer};

pub(crate) fn serialize<S: Serializer>(bytes: &[u8], to: S) -> Result<S::Ok, S::Error> {
    to.serialize_bytes(bytes)
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<u8>, D::Error> {
    Bytes::deserialize(from).map(Into::into)
}

#[cfg(test)]
mod tests {
    use crate::block_journal::JournalRecord;
    use crate::orchestrator::BlockDataBroadcast;
    use alloy_primitives::B256;
    use serde::{Deserialize, Serialize, de::DeserializeOwned};

    /// The two forms as they were, every field as serde takes it.
    #[derive(Serialize, Deserialize)]
    struct PlainRecord {
        block_hash: B256,
        parent_hash: B256,
        number: u64,
        view: u64,
        native_header: Option<Vec<u8>>,
        block_data: Vec<u8>,
    }

    #[derive(Serialize, Deserialize)]
    struct PlainBroadcast {
        block_hash: B256,
        view: u64,
        payload_json: Vec<u8>,
        #[serde(default)]
        timestamp: u64,
        #[serde(default)]
        execution_output: Option<Vec<u8>>,
        #[serde(default)]
        leader_ready_unix_ms: u64,
        #[serde(default)]
        native_header_rlp: Option<Vec<u8>>,
    }

    /// Both write the same bytes, and each reads what the other wrote.
    fn same<New: Serialize + DeserializeOwned, Plain: Serialize + DeserializeOwned>(
        new: &New,
        plain: &Plain,
    ) {
        let bytes = bincode::serialize(plain).unwrap();
        assert_eq!(bincode::serialize(new).unwrap(), bytes);
        assert_eq!(bincode::serialized_size(new).unwrap(), bytes.len() as u64);
        let read: New = bincode::deserialize(&bytes).unwrap();
        assert_eq!(bincode::serialize(&read).unwrap(), bytes);
        let read: Plain = bincode::deserialize(&bincode::serialize(new).unwrap()).unwrap();
        assert_eq!(bincode::serialize(&read).unwrap(), bytes);
        // Cut short anywhere, neither reads it.
        for cut in 0..bytes.len() {
            assert!(bincode::deserialize::<New>(&bytes[..cut]).is_err());
            assert!(bincode::deserialize::<Plain>(&bytes[..cut]).is_err());
        }
    }

    #[test]
    fn the_wire_and_the_journal_keep_their_bytes() {
        let (hash, parent) = (B256::repeat_byte(0x11), B256::repeat_byte(0x22));
        for body in [
            vec![],
            vec![7],
            (0..=255).cycle().take(700).collect::<Vec<u8>>(),
        ] {
            for header in [None, Some(vec![]), Some(vec![0xf9, 2, 1])] {
                same(
                    &JournalRecord {
                        block_hash: hash,
                        parent_hash: parent,
                        number: 5,
                        view: 6,
                        native_header: header.clone(),
                        block_data: body.clone(),
                    },
                    &PlainRecord {
                        block_hash: hash,
                        parent_hash: parent,
                        number: 5,
                        view: 6,
                        native_header: header.clone(),
                        block_data: body.clone(),
                    },
                );
                same(
                    &BlockDataBroadcast {
                        block_hash: hash,
                        view: 6,
                        payload_json: body.clone(),
                        timestamp: 9,
                        execution_output: header.clone(),
                        leader_ready_unix_ms: 10,
                        native_header_rlp: header.clone(),
                    },
                    &PlainBroadcast {
                        block_hash: hash,
                        view: 6,
                        payload_json: body.clone(),
                        timestamp: 9,
                        execution_output: header.clone(),
                        leader_ready_unix_ms: 10,
                        native_header_rlp: header.clone(),
                    },
                );
            }
        }
    }

    /// `cargo test --profile profiling -- --ignored --nocapture whole_bytes`
    #[test]
    #[ignore = "a measurement"]
    fn a_body_of_35_mb_encoded_and_decoded() {
        let body: Vec<u8> = (0..35 << 20).map(|i: u32| (i ^ (i >> 7)) as u8).collect();
        let new = BlockDataBroadcast {
            block_hash: B256::ZERO,
            view: 1,
            payload_json: body.clone(),
            timestamp: 1,
            execution_output: None,
            leader_ready_unix_ms: 1,
            native_header_rlp: None,
        };
        let plain = PlainBroadcast {
            block_hash: B256::ZERO,
            view: 1,
            payload_json: body,
            timestamp: 1,
            execution_output: None,
            leader_ready_unix_ms: 1,
            native_header_rlp: None,
        };
        fn median(mut run: impl FnMut()) -> f64 {
            let mut ms: Vec<_> = (0..21)
                .map(|_| {
                    let started = std::time::Instant::now();
                    run();
                    started.elapsed().as_secs_f64() * 1e3
                })
                .collect();
            ms.sort_by(f64::total_cmp);
            ms[10]
        }
        let bytes = bincode::serialize(&plain).unwrap();
        println!(
            "encode: plain {:.1} ms, whole {:.1} ms",
            median(|| drop(std::hint::black_box(bincode::serialize(&plain)))),
            median(|| drop(std::hint::black_box(bincode::serialize(&new))))
        );
        println!(
            "decode: plain {:.1} ms, whole {:.1} ms",
            median(|| drop(std::hint::black_box(
                bincode::deserialize::<PlainBroadcast>(&bytes)
            ))),
            median(|| drop(std::hint::black_box(bincode::deserialize::<
                BlockDataBroadcast,
            >(&bytes))))
        );
    }
}
