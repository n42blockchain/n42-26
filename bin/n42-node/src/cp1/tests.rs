//! Spec section 9 negatives and the accept path, on [`Fixture`] bundles.

use super::fixture::{self, Fixture, State};
use super::*;

fn refusal(fixture: &Fixture) -> String {
    format!(
        "{:#}",
        fixture.verify().expect_err("the bundle must be refused")
    )
}

fn assert_refused(fixture: &Fixture, needle: &str) {
    let message = refusal(fixture);
    assert!(
        message.contains(needle),
        "{message:?} does not mention {needle:?}"
    );
}

#[test]
fn a_valid_bundle_is_accepted_and_q_is_the_highest_verified_view() {
    let fixture = Fixture::new(3, 1);
    let verified = fixture.verify().unwrap();
    assert_eq!(verified.anchor.pivot.number(), 3);
    assert_eq!(verified.anchor.pivot.hash, fixture.headers[3].hash());
    assert_eq!(verified.anchor.next.hash, fixture.headers[4].hash());
    assert_eq!(verified.anchor.qc_block, (4, fixture.headers[4].hash()));
    assert_eq!(verified.anchor.post_state_root(), fixture.root());
    let ancestors: Vec<u64> = verified
        .anchor
        .ancestors
        .iter()
        .map(RawHeader::number)
        .collect();
    assert_eq!(ancestors, vec![1, 2]);
    // The anchor QC is on view 4; the QCs embedded in headers 2..4 are on
    // views 1..3.
    assert_eq!(verified.anchor.q, 4);
    assert_eq!(B256::from(verified.tree.clone().root()), fixture.root());
    assert!(verified.counts.tombstones >= 2, "{:?}", verified.counts);
    assert_eq!(verified.accounts, fixture.state.accounts.len() as u64);
    let slots: usize = fixture
        .state
        .accounts
        .values()
        .map(|account| account.storage.as_ref().map_or(0, |storage| storage.len()))
        .sum();
    assert_eq!(verified.slots, slots as u64);
    assert!(verified.slots >= 2);
    assert_eq!(verified.manifest.pivot_number, 3);
    assert_eq!(verified.dump.empty_leaves, 0);
}

#[test]
fn a_qc_on_a_later_block_with_the_chain_down_to_p_plus_1_is_accepted() {
    let fixture = Fixture::new(3, 3);
    let verified = fixture.verify().unwrap();
    assert_eq!(verified.anchor.qc_block.0, 6);
    assert_eq!(verified.anchor.next.number(), 4);
    assert_eq!(verified.anchor.q, 6);
    // devlog-283: the init stores P+2..=Q, so Q is known at start.
    let above: Vec<u64> = verified
        .anchor
        .above_next
        .iter()
        .map(|h| h.number())
        .collect();
    assert_eq!(above, vec![5, 6]);
    assert_eq!(
        verified.anchor.above_next.last().unwrap().hash,
        verified.anchor.qc_block.1
    );
}

#[test]
fn a_pivot_above_255_carries_exactly_255_ancestors() {
    let fixture = Fixture::new(260, 1);
    let verified = fixture.verify().unwrap();
    assert_eq!(verified.anchor.lowest, 5);
    assert_eq!(verified.anchor.ancestors.len(), 255);
    assert!(
        verified.anchor.above_next.is_empty(),
        "Q = P+1: nothing above P+1"
    );
    // 257 headers: more than the network's 256, within the CP1 bound.
    let payload = CommitQcPayload::decode_bounded(
        &std::fs::read(fixture.path(COMMIT_QC)).unwrap(),
        CP1_MAX_COMMIT_QC_HEADERS,
    )
    .unwrap();
    assert_eq!(payload.headers.len(), 257);
    assert!(CommitQcPayload::decode(&std::fs::read(fixture.path(COMMIT_QC)).unwrap()).is_err());
}

#[test]
fn a_flipped_byte_in_any_file_is_a_sha256_refusal() {
    for name in DATA_FILES {
        let fixture = Fixture::new(3, 1);
        let mut bytes = std::fs::read(fixture.path(name)).unwrap();
        let at = bytes.len() / 2;
        bytes[at] ^= 0x01;
        std::fs::write(fixture.path(name), bytes).unwrap();
        let message = refusal(&fixture);
        assert!(
            message.contains("sha256") && message.contains(name),
            "{name}: {message}"
        );
    }
}

#[test]
fn the_manifest_must_name_this_chain_and_format() {
    let fixture = Fixture::new(3, 1);
    fixture.write_manifest(|m| m.format = "n42-profile1-snapshot-bundle/1".to_owned());
    assert_refused(&fixture, "a Profile-1 node reads only");

    fixture.write_manifest(|m| m.chain_id = 1143);
    assert_refused(
        &fixture,
        "chain_id: the manifest says 1143, the files give 1144",
    );

    fixture.write_manifest(|m| m.genesis_hash = B256::repeat_byte(7));
    assert_refused(&fixture, "genesis_hash: the manifest says 0x0707");

    fixture.write_manifest(|m| m.deferred_depth = 2);
    assert_refused(
        &fixture,
        "deferred_depth: the manifest says 2, the files give 1",
    );

    fixture.write_manifest(|m| {
        m.files_sha256.remove(STATE);
    });
    assert_refused(&fixture, "lists no sha256 for state.jsonl");

    for bad in ["../state.jsonl", "sub/state.jsonl", ""] {
        fixture.write_manifest(|m| {
            m.files_sha256.insert(bad.to_owned(), "00".to_owned());
        });
        assert_refused(&fixture, "not a file of the bundle");
    }

    fixture.write_manifest(|m| m.anchor_qc_view = 99);
    assert_refused(
        &fixture,
        "anchor_qc_view: the manifest says 99, the files give 4",
    );

    fixture.write_manifest(|m| m.post_state_root = B256::repeat_byte(9));
    assert_refused(&fixture, "post_state_root: the manifest says 0x0909");

    fixture.write_manifest(|m| m.pivot_number = 2);
    assert_refused(
        &fixture,
        "pivot_number: the manifest says 2, the files give 3",
    );

    fixture.write_manifest(|_| {});
    fixture.verify().unwrap();
}

#[test]
fn a_bundle_of_another_genesis_is_refused() {
    // Same validators and chain id but another genesis (chain id differs in
    // config, so the genesis hash differs too).
    let fixture = Fixture::new(3, 1);
    let other = Cp1Chain::from_genesis(&fixture::genesis(fixture::chain_shape(1145))).unwrap();
    let message = format!(
        "{:#}",
        verify_bundle(fixture.dir.path(), &other).unwrap_err()
    );
    assert!(
        message.contains("chain_id: the manifest says 1144, the files give 1145"),
        "{message}"
    );
}

#[test]
fn a_qc_signed_for_another_genesis_is_refused() {
    let identity = H2V4ChainIdentity {
        chain_id: 1144,
        genesis_hash: B256::repeat_byte(0x42),
    };
    let fixture = Fixture::with_identity(3, 1, Some(identity));
    assert_refused(
        &fixture,
        "is not a commit-domain quorum of the genesis validator set",
    );
}

#[test]
fn a_qc_in_the_vote_domain_or_without_quorum_is_refused() {
    let fixture = Fixture::new(3, 1);
    let block = fixture.headers[4].hash();
    let message = n42_network::h2_v4::vote_signing_message(fixture.chain.identity(), 4, block);
    let signatures: Vec<_> = fixture.keys[..4]
        .iter()
        .map(|k| k.sign_h2_v4(&message))
        .collect();
    let refs: Vec<_> = signatures.iter().collect();
    let mut qc = fixture.anchor_qc.clone();
    qc.aggregate_signature = n42_primitives::bls::AggregateSignature::aggregate(&refs)
        .unwrap()
        .to_bytes()
        .to_vec();
    fixture::write_payload(&fixture, &qc, 4, 1);
    fixture.write_manifest(|_| {});
    assert_refused(&fixture, "vote domain");

    // Two signers of five: no quorum.
    let mut qc = fixture::commit_qc(&fixture.keys, fixture.chain.identity(), 4, block);
    qc.signers_bitmap = vec![5, 0, 0b0000_0011];
    fixture::write_payload(&fixture, &qc, 4, 1);
    fixture.write_manifest(|_| {});
    assert_refused(&fixture, "is not a commit-domain quorum");
}

#[test]
fn a_qc_naming_only_p_is_refused() {
    let fixture = Fixture::new(3, 1);
    let qc = fixture::commit_qc(
        &fixture.keys,
        fixture.chain.identity(),
        3,
        fixture.headers[3].hash(),
    );
    fixture::write_payload(&fixture, &qc, 3, 1);
    fixture.write_manifest(|m| {
        m.anchor_block_number = 3;
        m.anchor_qc_view = 3;
    });
    assert_refused(&fixture, "names block 3");
}

/// Block P+1 may ask for the hashes of P-255..=P: 256 headers.
#[test]
fn a_bundle_without_every_header_of_the_blockhash_window_is_refused() {
    let p = 260;
    let fixture = Fixture::new(p, 1);
    fixture.verify().expect("headers 5..=260 are the whole window");

    // One short at the bottom: 255 headers.
    fixture::write_payload(&fixture, &fixture.anchor_qc, p + 1, 6);
    fixture.write_manifest(|_| {});
    assert_refused(
        &fixture,
        "holds 255 of the 256 headers 5..=260 that BLOCKHASH in block 261 may ask for (block 5 is missing)",
    );

    // A gap in the middle, with a header below the window to keep the count.
    let numbers = (4..=p + 1).rev().filter(|n| *n != 100);
    fixture::write_payload_of(&fixture, &fixture.anchor_qc, numbers);
    fixture.write_manifest(|_| {});
    assert_refused(
        &fixture,
        "holds 255 of the 256 headers 5..=260 that BLOCKHASH in block 261 may ask for (block 100 is missing)",
    );

    // The same header twice is one header.
    let numbers = (5..=p + 1).rev().map(|n| if n == 100 { 101 } else { n });
    fixture::write_payload_of(&fixture, &fixture.anchor_qc, numbers);
    fixture.write_manifest(|_| {});
    assert_refused(&fixture, "holds 255 of the 256 headers");
}

/// A chain shorter than the window needs its blocks 1..=P; the genesis is the
/// datadir's own.
#[test]
fn a_chain_shorter_than_the_blockhash_window_needs_all_its_headers() {
    for p in [1, 3, 254, 255, 256] {
        let fixture = Fixture::new(p, 1);
        fixture
            .verify()
            .unwrap_or_else(|error| panic!("P = {p}: {error}"));
        if p > 1 {
            fixture::write_payload(&fixture, &fixture.anchor_qc, p + 1, 2);
            fixture.write_manifest(|_| {});
            let needle = format!("holds {} of the {p} headers 1..={p} that BLOCKHASH", p - 1);
            assert_refused(&fixture, &needle);
        }
    }
}

#[test]
fn the_header_chain_must_hold_p_and_p_plus_1_and_reach_max_p_minus_255_1() {
    // A chain that stops above block 1.
    let fixture = Fixture::new(3, 1);
    fixture::write_payload(&fixture, &fixture.anchor_qc, 4, 2);
    fixture.write_manifest(|_| {});
    assert_refused(
        &fixture,
        "holds 2 of the 3 headers 1..=3 that BLOCKHASH in block 4 may ask for (block 1 is missing)",
    );

    // next-header.rlp is not P+1 of the chain.
    let fixture = Fixture::new(3, 1);
    std::fs::write(fixture.path(NEXT_HEADER), fixture.headers[2].encode()).unwrap();
    fixture.write_manifest(|_| {});
    assert_refused(&fixture, "not the child of block 3");

    // A header P that is not the chain's.
    let fixture = Fixture::new(3, 1);
    let mut other = fixture.headers[3].clone();
    other.header.gas_used = 1;
    std::fs::write(fixture.path(HEADER), other.encode()).unwrap();
    fixture.write_manifest(|m| m.pivot_hash = other.hash());
    assert_refused(&fixture, "not the child of block 3");

    // A non-canonical encoding of header P (trailing byte).
    let fixture = Fixture::new(3, 1);
    let mut raw = fixture.headers[3].encode();
    raw.push(0);
    std::fs::write(fixture.path(HEADER), raw).unwrap();
    fixture.write_manifest(|_| {});
    assert_refused(&fixture, "not a Profile-1 header");
}

#[test]
fn a_header_above_p_must_pass_the_header_rules() {
    // Header P+2 re-sealed by a key that is not its leader's.
    let mut fixture = Fixture::new(3, 2);
    let mut bad = fixture.headers[5].clone();
    bad.seal(&n42_primitives::BlsSecretKey::key_gen(&[99; 32]).unwrap())
        .unwrap();
    fixture.headers[5] = bad.clone();
    fixture.anchor_qc = fixture::commit_qc(&fixture.keys, fixture.chain.identity(), 5, bad.hash());
    fixture::write_payload(&fixture, &fixture.anchor_qc, 5, 1);
    fixture.write_manifest(|_| {});
    assert_refused(&fixture, "block 5");
}

#[test]
fn fmt01_and_fmt02_snapshots_are_refused() {
    for (magic, needle) in [(1u8, "FMT_01_V1"), (2u8, "FMT_02_LEAF_FORM")] {
        let fixture = Fixture::new(3, 1);
        let mut bytes = fixture.qmdb.clone();
        bytes[7] = magic;
        std::fs::write(fixture.path(QMDB), bytes).unwrap();
        fixture.write_manifest(|_| {});
        assert_refused(&fixture, needle);
    }
}

#[test]
fn the_snapshot_must_be_labelled_with_this_chain_and_pivot_and_recompute_to_the_root() {
    let fixture = Fixture::new(3, 1);
    let tree = {
        let mut tree = n42_chainspec::profile1::qmdb_genesis_tree(&fixture.genesis).unwrap();
        tree.apply_sorted_ops([n42_twig_core::qmdb_compat::QmdbOperation {
            key: [9; 32],
            value: Some(vec![1]),
        }])
        .unwrap();
        tree
    };
    let p = (3, fixture.headers[3].hash());
    let cases = [
        (
            fixture::encode_fmt03(&tree, 1144, fixture.chain.genesis_hash, p.0, p.1),
            "is not header(P+1).stateRoot",
        ),
        (
            fixture::encode_fmt03(&tree, 1143, fixture.chain.genesis_hash, p.0, p.1),
            "labelled chain 1143",
        ),
        (
            fixture::encode_fmt03(&tree, 1144, fixture.chain.genesis_hash, 2, p.1),
            "is at block 2",
        ),
    ];
    for (bytes, needle) in cases {
        std::fs::write(fixture.path(QMDB), bytes).unwrap();
        fixture.write_manifest(|_| {});
        assert_refused(&fixture, needle);
    }
    // A broken stream (one value byte changed, trailer resealed): the
    // recomputed root differs from the header's.
    let mut bytes = fixture.qmdb.clone();
    let end = bytes.len() - 32;
    bytes[end - 1] ^= 1;
    let digest = blake3::hash(&bytes[..end]);
    bytes[end..].copy_from_slice(digest.as_bytes());
    std::fs::write(fixture.path(QMDB), bytes).unwrap();
    fixture.write_manifest(|_| {});
    assert_refused(&fixture, "qmdb.bin");
}

#[test]
fn the_dump_must_be_exactly_the_tree() {
    let fixture = Fixture::new(3, 1);

    // One extra row.
    let mut extra = fixture.state.clone();
    extra.accounts.insert(
        Address::repeat_byte(0xfe),
        GenesisAccount {
            balance: alloy_primitives::U256::from(1),
            ..Default::default()
        },
    );
    fixture.write_dump(&extra);
    fixture.write_manifest(|_| {});
    assert_refused(&fixture, "is not authenticated by the QMDB root");

    // One missing row.
    let mut missing = fixture.state.clone();
    let first = *missing.accounts.keys().next().unwrap();
    missing.accounts.remove(&first);
    fixture.write_dump(&missing);
    fixture.write_manifest(|_| {});
    assert_refused(&fixture, "does not cover the QMDB state");

    // One missing slot.
    let mut slot = fixture.state.clone();
    let contract = Address::repeat_byte(0xc1);
    slot.accounts
        .get_mut(&contract)
        .unwrap()
        .storage
        .as_mut()
        .unwrap()
        .pop_first();
    fixture.write_dump(&slot);
    fixture.write_manifest(|_| {});
    assert_refused(&fixture, "does not cover the QMDB state");

    // A slot the tree cleared, written back as non-zero.
    let mut cleared = fixture.state.clone();
    cleared
        .accounts
        .get_mut(&contract)
        .unwrap()
        .storage
        .as_mut()
        .unwrap()
        .insert(B256::with_last_byte(3), B256::with_last_byte(4));
    fixture.write_dump(&cleared);
    fixture.write_manifest(|_| {});
    assert_refused(&fixture, "is not authenticated by the QMDB root");

    // A zero slot is absent from the tree: accepted.
    let mut zero = fixture.state.clone();
    zero.accounts
        .get_mut(&contract)
        .unwrap()
        .storage
        .as_mut()
        .unwrap()
        .insert(B256::with_last_byte(3), B256::ZERO);
    fixture.write_dump(&zero);
    fixture.write_manifest(|_| {});
    fixture.verify().unwrap();

    // Different code for the contract.
    let mut code = fixture.state.clone();
    code.accounts.get_mut(&contract).unwrap().code = Some(vec![0x00].into());
    fixture.write_dump(&code);
    fixture.write_manifest(|_| {});
    assert_refused(&fixture, "is not authenticated by the QMDB root");

    // Rows out of order (a row repeated).
    fixture.write_dump(&fixture.state);
    let text = std::fs::read_to_string(fixture.path(STATE)).unwrap();
    let last = text.lines().last().unwrap().to_owned();
    std::fs::write(fixture.path(STATE), format!("{text}{last}\n")).unwrap();
    fixture.write_manifest(|_| {});
    assert_refused(&fixture, "strictly ascending");

    // The dump's root line.
    let text = std::fs::read_to_string(fixture.path(STATE)).unwrap();
    let rest: String = text.lines().skip(1).map(|l| format!("{l}\n")).collect();
    std::fs::write(
        fixture.path(STATE),
        format!(
            "{}\n{rest}",
            serde_json::json!({ "root": B256::repeat_byte(3) })
        ),
    )
    .unwrap();
    fixture.write_manifest(|_| {});
    assert_refused(&fixture, "state.jsonl's root");

    let _: State = fixture.state.clone();
}

/// A retained empty-account leaf (`[0]`) without a dump row is not carried
/// by the plain state: clients may compute different roots when one is
/// touched, so the bundle is refused. With a row it is carried (accepted).
#[test]
fn a_retained_empty_account_without_a_dump_row_is_refused() {
    let fixture = Fixture::with_retained_empty(3, 1);
    assert_eq!(fixture.state.retained_empty.len(), 1);
    assert_refused(
        &fixture,
        "the snapshot holds 1 empty-account leaves that the plain state does not carry; clients may compute different roots when one is touched — do not start; call the coordinator",
    );
    let mut with_row = fixture.state.clone();
    for address in &fixture.state.retained_empty {
        with_row
            .accounts
            .insert(*address, GenesisAccount::default());
    }
    fixture.write_dump(&with_row);
    fixture.write_manifest(|_| {});
    let counts = fixture.verify().unwrap().dump;
    assert_eq!(
        (
            counts.empty_leaves,
            counts.empty_rows,
            counts.empty_without_row()
        ),
        (1, 1, 0)
    );
}

#[test]
fn a_forbidden_variable_is_refused() {
    refuse_forbidden_env(["PATH", "HOME", "N42_DATA_DIR", "RUST_LOG"]).unwrap();
    for name in [
        "N42_GOV5_STATE_ROOT_TRUST",
        "N42_GOV5_QMDB_LEAF_FORM",
        "N42_CHAIN_ID",
        "N42_SKIP_STATE_ROOT",
    ] {
        let message = refuse_forbidden_env(["PATH", name])
            .unwrap_err()
            .to_string();
        assert!(message.contains(name), "{message}");
    }
}

#[test]
fn a_genesis_without_profile_1_is_refused() {
    let mut genesis = fixture::genesis(fixture::chain_shape(1144));
    genesis.config.extra_fields.remove("n42Profile");
    assert!(
        Cp1Chain::from_genesis(&genesis)
            .unwrap_err()
            .to_string()
            .contains("Profile-1 chain only")
    );
}

/// One RLP list item holding `items` (already encoded).
fn rlp_list(items: &[Vec<u8>]) -> Vec<u8> {
    let payload_length = items.iter().map(Vec::len).sum();
    let mut out = Vec::new();
    alloy_rlp::Header {
        list: true,
        payload_length,
    }
    .encode(&mut out);
    for item in items {
        out.extend_from_slice(item);
    }
    out
}

/// A signed EIP-1559 transfer in its EIP-2718 bytes, as an RLP string.
fn tx_item() -> Vec<u8> {
    use alloy_consensus::SignableTransaction as _;
    use alloy_eips::eip2718::Encodable2718 as _;
    let tx = alloy_consensus::TxEip1559 {
        chain_id: 1144,
        nonce: 0,
        gas_limit: 21_000,
        max_fee_per_gas: 1_000_000_000,
        max_priority_fee_per_gas: 1,
        to: alloy_primitives::TxKind::Call(Address::with_last_byte(7)),
        value: alloy_primitives::U256::from(1),
        ..Default::default()
    };
    let signed = tx.into_signed(alloy_primitives::Signature::test_signature());
    let bytes = alloy_consensus::TxEnvelope::from(signed).encoded_2718();
    alloy_rlp::encode(alloy_primitives::Bytes::from(bytes))
}

/// CP1 next-block amendment, rule 1: a bundle without the file imports as
/// today; with it, block P+1 is verified and handed to the init.
#[test]
fn a_bundle_with_or_without_next_block_is_accepted() {
    let fixture = Fixture::new(3, 1);
    assert!(fixture.verify().unwrap().next_block.is_none(), "no file");

    let raw = fixture.block_rlp(4, &Fixture::next_block_body());
    fixture.write_next_block(&raw);
    let verified = fixture.verify().unwrap();
    assert_eq!(verified.next_block.as_deref(), Some(raw.as_slice()));
    let block = check_next_block_bytes(&raw, &verified.anchor.next).unwrap();
    assert_eq!(block.block_hash, fixture.headers[4].hash());

    // Not listed in the manifest: not part of the bundle, ignored.
    fixture.write_manifest(|_| {});
    assert!(fixture.path(NEXT_BLOCK).exists());
    assert!(fixture.verify().unwrap().next_block.is_none());
}

/// Rule 1: a manifest that lists the file without the file is broken.
#[test]
fn a_listed_next_block_that_is_missing_or_altered_is_refused() {
    let fixture = Fixture::new(3, 1);
    fixture.write_next_block(&fixture.block_rlp(4, &Fixture::next_block_body()));
    std::fs::remove_file(fixture.path(NEXT_BLOCK)).unwrap();
    assert_refused(&fixture, NEXT_BLOCK);

    let fixture = Fixture::new(3, 1);
    fixture.write_next_block(&fixture.block_rlp(4, &Fixture::next_block_body()));
    let mut bytes = std::fs::read(fixture.path(NEXT_BLOCK)).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0x01;
    std::fs::write(fixture.path(NEXT_BLOCK), bytes).unwrap();
    let message = refusal(&fixture);
    assert!(
        message.contains("sha256") && message.contains(NEXT_BLOCK),
        "{message}"
    );
}

/// A next-block file built from the fixture.
type BlockOf = Box<dyn Fn(&Fixture) -> Vec<u8>>;

/// Rule 2: every binding of the body to header P+1, each a refusal of the
/// whole bundle.
#[test]
fn a_next_block_not_bound_to_header_p_plus_1_is_refused() {
    let empty = vec![0xc0];
    let reward = rlp_list(&[
        alloy_rlp::encode(Address::with_last_byte(1)),
        alloy_rlp::encode(alloy_primitives::U256::from(5)),
    ]);
    let cases: Vec<(&str, BlockOf, &str)> = vec![
        (
            "(a) the block is another header than next-header.rlp",
            Box::new(|f: &Fixture| f.block_rlp(5, &Fixture::next_block_body())),
            "next-header.rlp is block 4",
        ),
        (
            "(a) the block is the pivot",
            Box::new(|f: &Fixture| f.block_rlp(3, &Fixture::next_block_body())),
            "next-header.rlp is block 4",
        ),
        (
            "(b) a transaction the header's tx root does not hold",
            Box::new(|f: &Fixture| {
                f.block_rlp(4, &[rlp_list(&[tx_item()]), vec![0xc0], vec![0xc0]])
            }),
            "transaction root mismatch",
        ),
        (
            "(d) a reward the header's withdrawals root does not hold",
            Box::new(move |f: &Fixture| {
                f.block_rlp(
                    4,
                    &[
                        vec![0xc0],
                        vec![0xc0],
                        rlp_list(std::slice::from_ref(&reward)),
                    ],
                )
            }),
            "rewards do not match",
        ),
        (
            "(e) a verifier",
            Box::new(|f: &Fixture| {
                f.block_rlp(4, &[vec![0xc0], rlp_list(&[vec![0x01]]), vec![0xc0]])
            }),
            "body_verifiers",
        ),
        (
            "(e) a fifth element, even empty",
            Box::new(move |f: &Fixture| {
                f.block_rlp(4, &[vec![0xc0], vec![0xc0], vec![0xc0], empty.clone()])
            }),
            "body_zkproof",
        ),
        (
            "a missing body element",
            Box::new(|f: &Fixture| f.block_rlp(4, &[vec![0xc0], vec![0xc0]])),
            "not block P+1 with a bound body",
        ),
    ];
    for (case, raw, needle) in cases {
        let fixture = Fixture::new(3, 2);
        fixture.write_next_block(&raw(&fixture));
        let message = refusal(&fixture);
        assert!(
            message.contains(NEXT_BLOCK) && message.contains(needle),
            "{case}: {message:?} does not mention {needle:?}"
        );
    }
}

/// gov5's shared vector v2 (n42-gov5 a5021717,
/// `internal/snapshotjoin/testdata/cp1_next_block_vector_v2.json`): a full
/// bundle with `next-block.rlp` (an EIP-155 legacy tx and two EIP-1559 txs,
/// two rewards) on an AM39 genesis.
pub(crate) struct Gov5Vector {
    pub(crate) json: serde_json::Value,
    pub(crate) dir: tempfile::TempDir,
}

impl Gov5Vector {
    pub(crate) const SHA256: &'static str =
        "86692c45ef570fc781303d2f0063f2f7f2a8eb91f88deae96864ff28a61d33df";

    /// gov5 a3f845273's v3: v2's chain, its `bundle.json` with
    /// `empty_counts_complete` and the three empty-account counters.
    pub(crate) const V3_SHA256: &'static str =
        "d39d234f468d3dabba6ae52012940079c702b8bf1650195f8d45917eae0c5015";

    /// The vector's bundle files and `genesis.json` in a fresh directory
    /// (bundle under `bundle/`).
    pub(crate) fn load() -> Self {
        Self::load_file("testdata/cp1_next_block_vector_v2.json", Self::SHA256)
    }

    /// v3 (see [`Self::V3_SHA256`]).
    pub(crate) fn load_v3() -> Self {
        Self::load_file("testdata/cp1_next_block_vector_v3.json", Self::V3_SHA256)
    }

    fn load_file(name: &str, sha256: &str) -> Self {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
        assert_eq!(
            sha256_file(&path).unwrap(),
            sha256,
            "the vector as gov5 shipped it"
        );
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("bundle");
        std::fs::create_dir(&bundle).unwrap();
        for (name, hex) in json["bundle_files_hex"].as_object().unwrap() {
            let bytes = alloy_primitives::hex::decode(hex.as_str().unwrap()).unwrap();
            std::fs::write(bundle.join(name), bytes).unwrap();
        }
        std::fs::write(
            dir.path().join("genesis.json"),
            serde_json::to_vec_pretty(&json["genesis"]).unwrap(),
        )
        .unwrap();
        Self { json, dir }
    }

    pub(crate) fn bundle(&self) -> std::path::PathBuf {
        self.dir.path().join("bundle")
    }

    pub(crate) fn genesis_path(&self) -> std::path::PathBuf {
        self.dir.path().join("genesis.json")
    }

    pub(crate) fn chain(&self) -> Cp1Chain {
        let genesis: Genesis = serde_json::from_value(self.json["genesis"].clone()).unwrap();
        Cp1Chain::from_genesis(&genesis).unwrap()
    }

    pub(crate) fn hash(&self, key: &str) -> B256 {
        self.json[key].as_str().unwrap().parse().unwrap()
    }
}

#[test]
fn gov5_vector_v2_bundle_and_next_block_are_accepted() {
    let vector = Gov5Vector::load();
    let chain = vector.chain();
    assert_eq!(chain.genesis_hash, vector.hash("genesis_hash"));
    let verified = verify_bundle(&vector.bundle(), &chain).unwrap();
    assert_eq!(verified.anchor.pivot.hash, vector.hash("header_p_hash"));
    assert_eq!(verified.anchor.next.hash, vector.hash("block_hash"));
    let raw = verified
        .next_block
        .expect("the vector carries next-block.rlp");
    let want = vector.json["next_block_file_hex"].as_str().unwrap();
    assert_eq!(raw, alloy_primitives::hex::decode(want).unwrap());
    assert_eq!(
        alloy_primitives::hex::encode(sha2::Sha256::digest(&raw)),
        vector.json["next_block_file_sha256"].as_str().unwrap()
    );
    let block = check_next_block_bytes(&raw, &verified.anchor.next).unwrap();
    assert_eq!(block.header.transactions_root, vector.hash("tx_root"));
    assert_eq!(
        block.header.withdrawals_root,
        Some(vector.hash("rewards_root"))
    );
    assert_eq!(block.transactions.len(), 3);
    assert_eq!(block.rewards.len(), 2);
}

/// The vector's next block with one transaction byte changed (its manifest
/// sha256 updated): the tx root no longer matches and the bundle is
/// refused, not imported without the file.
#[test]
fn gov5_vector_v2_with_an_altered_transaction_is_refused() {
    let vector = Gov5Vector::load();
    let chain = vector.chain();
    let path = vector.bundle().join(NEXT_BLOCK);
    let mut raw = std::fs::read(&path).unwrap();
    // The last transaction's last byte (an s-value byte of its signature).
    let block = n42_network::decode_profile1_block_rlp(&raw).unwrap();
    use alloy_eips::eip2718::Encodable2718 as _;
    let last = block.transactions.last().unwrap().encoded_2718();
    let at = raw
        .windows(last.len())
        .position(|window| window == last.as_slice())
        .unwrap()
        + last.len()
        - 1;
    raw[at] ^= 0x01;
    std::fs::write(&path, &raw).unwrap();
    let manifest_path = vector.bundle().join(MANIFEST);
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    manifest["files_sha256"][NEXT_BLOCK] = serde_json::json!(sha256_file(&path).unwrap());
    std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let message = format!("{:#}", verify_bundle(&vector.bundle(), &chain).unwrap_err());
    assert!(message.contains(NEXT_BLOCK), "{message}");
}

// ── Review (task 14): empty-account leaves with and without storage ──────────

fn empty_row(storage: &[(u8, u8)]) -> GenesisAccount {
    fixture::account(0, 0, None, storage)
}

fn rewrite_dump(fixture: &Fixture, rows: &[(Address, GenesisAccount)]) {
    let mut state = fixture.state.clone();
    for (address, row) in rows {
        state.accounts.insert(*address, row.clone());
    }
    fixture.write_dump(&state);
    fixture.write_manifest(|_| {});
}

/// An empty account with storage and no dump row: its slot leaves are not
/// covered either, so the coverage check refuses it (before the new count
/// refusal, with the coverage message).
#[test]
fn review_retained_empty_with_storage_and_no_row_is_refused() {
    let with_storage = Address::repeat_byte(0xe1);
    let fixture = Fixture::with_extra_empties(3, 1, &[(with_storage, vec![(5, 6)])]);
    // Neither empty account has a row.
    assert_refused(&fixture, "does not cover the QMDB state");
    // Only the storage-less one (0xe0) has a row.
    rewrite_dump(&fixture, &[(Address::repeat_byte(0xe0), empty_row(&[]))]);
    assert_refused(&fixture, "does not cover the QMDB state");
}

/// An empty account with storage and a row carrying that storage is
/// accepted and counted once as an empty leaf; its slot is counted.
#[test]
fn review_retained_empty_with_storage_and_its_row_is_accepted() {
    let with_storage = Address::repeat_byte(0xe1);
    let fixture = Fixture::with_extra_empties(3, 1, &[(with_storage, vec![(5, 6)])]);
    let base_slots = Fixture::new(3, 1).verify().unwrap().slots;
    rewrite_dump(
        &fixture,
        &[
            (Address::repeat_byte(0xe0), empty_row(&[])),
            (with_storage, empty_row(&[(5, 6)])),
        ],
    );
    let verified = fixture.verify().unwrap();
    assert_eq!(
        (
            verified.dump.empty_leaves,
            verified.dump.empty_rows,
            verified.dump.empty_without_row()
        ),
        (2, 2, 0)
    );
    assert_eq!(verified.slots, base_slots + 1);
    // The same row without its storage leaves the slot uncovered.
    rewrite_dump(
        &fixture,
        &[
            (Address::repeat_byte(0xe0), empty_row(&[])),
            (with_storage, empty_row(&[])),
        ],
    );
    assert_refused(&fixture, "does not cover the QMDB state");
    // A row whose storage value differs from the leaf.
    rewrite_dump(
        &fixture,
        &[
            (Address::repeat_byte(0xe0), empty_row(&[])),
            (with_storage, empty_row(&[(5, 7)])),
        ],
    );
    assert_refused(&fixture, "is not authenticated by the QMDB root");
}

/// Two storage-less empty leaves, one with a row: refused, counting one.
#[test]
fn review_two_retained_empties_one_row_counts_one() {
    let second = Address::repeat_byte(0xe1);
    let fixture = Fixture::with_extra_empties(3, 1, &[(second, vec![])]);
    assert_refused(&fixture, "the snapshot holds 2 empty-account leaves");
    rewrite_dump(&fixture, &[(second, empty_row(&[]))]);
    assert_refused(&fixture, "the snapshot holds 1 empty-account leaves");
    rewrite_dump(
        &fixture,
        &[
            (Address::repeat_byte(0xe0), empty_row(&[])),
            (second, empty_row(&[])),
        ],
    );
    let counts = fixture.verify().unwrap().dump;
    assert_eq!((counts.empty_leaves, counts.empty_rows), (2, 2));
}

/// A row for an empty account the tree does not hold (deleted) is refused.
#[test]
fn review_an_empty_row_without_a_leaf_is_refused() {
    let fixture = Fixture::new(3, 1);
    rewrite_dump(&fixture, &[(Address::repeat_byte(0xe0), empty_row(&[]))]);
    assert_refused(&fixture, "is not authenticated by the QMDB root");
}

/// The streaming path `n42-init-snapshot` uses ([`DumpCheck`] row by row,
/// then `finish`) refuses the same bundle as [`verify_bundle`].
#[test]
fn review_the_streaming_check_refuses_the_same_way() {
    let fixture = Fixture::with_retained_empty(3, 1);
    let (tree, _, _) = QmdbLeafTree::read_fmt03(std::io::Cursor::new(&fixture.qmdb)).unwrap();
    let mut check = DumpCheck::new(&tree);
    for (address, account) in &fixture.state.accounts {
        check.row(address, account).unwrap();
    }
    let error = format!("{:#}", check.finish().unwrap_err());
    assert!(
        error.contains("the snapshot holds 1 empty-account leaves"),
        "{error}"
    );
}

/// Cutover gate: the export's counters in `bundle.json` must equal this
/// init's accounts, slots and live keys; `retained_empty` counts only with
/// `empty_counts_complete: true`. A counter the manifest lacks is reported,
/// not read as 0.
#[test]
fn the_manifest_counters_must_equal_the_bundle() {
    let fixture = Fixture::new(3, 1);
    let verified = fixture.verify().unwrap();
    let (accounts, slots, live) = (
        verified.accounts,
        verified.slots,
        verified.tree.len() as u64,
    );
    // A manifest without counters: accepted, each reported.
    let lines = check_manifest_counts(&verified.manifest, &verified.dump, live).unwrap();
    assert!(
        lines[..3]
            .iter()
            .all(|line| line.contains("not in the manifest")),
        "{lines:?}"
    );
    assert!(
        lines[3..]
            .iter()
            .all(|line| line.contains("not counted by the exporter")),
        "{lines:?}"
    );

    let counters = |m: &mut Manifest, a: u64, s: u64, l: u64, r: u64, complete: Option<bool>| {
        for (name, value) in MANIFEST_COUNTERS
            .into_iter()
            .chain(EMPTY_COUNTERS)
            .zip([a, s, l, 0, 0, r])
        {
            m.extra.insert(name.to_owned(), serde_json::json!(value));
        }
        if let Some(complete) = complete {
            m.extra.insert(
                EMPTY_COUNTS_COMPLETE.to_owned(),
                serde_json::json!(complete),
            );
        }
    };
    fixture.write_manifest(|m| counters(m, accounts, slots, live, 0, Some(true)));
    fixture.verify().unwrap();
    for (a, s, l, r) in [
        (accounts + 1, slots, live, 0),
        (accounts, slots + 1, live, 0),
        (accounts, slots, live - 1, 0),
        (accounts, slots, live, 1),
        // Swapped accounts and slots.
        (slots, accounts, live, 0),
    ] {
        for complete in [Some(true), Some(false), None] {
            fixture.write_manifest(|m| counters(m, a, s, l, r, complete));
            let outcome = fixture.verify();
            // retained_empty differs only: refused only when it is counted.
            if (a, s, l) == (accounts, slots, live) && complete != Some(true) {
                outcome.unwrap();
            } else {
                let error = outcome.unwrap_err().to_string();
                assert!(error.contains("the manifest says"), "{error}");
            }
        }
    }
    fixture.write_manifest(|m| {
        m.extra
            .insert("accounts".to_owned(), serde_json::json!("many"));
    });
    assert!(fixture.verify().is_err());
    fixture.write_manifest(|m| {
        m.extra
            .insert(EMPTY_COUNTS_COMPLETE.to_owned(), serde_json::json!("yes"));
    });
    assert!(fixture.verify().is_err());
    // The flag true with one of the three missing: refused.
    for name in EMPTY_COUNTERS {
        fixture.write_manifest(|m| {
            counters(m, accounts, slots, live, 0, Some(true));
            m.extra.remove(name);
        });
        let error = fixture.verify().unwrap_err().to_string();
        assert!(error.contains(&format!("but no {name}")), "{error}");
    }
}

/// v2 (the pin exporter's shape: counters without `empty_counts_complete`)
/// and v3 (gov5 a3f845273: the flag and the three empty-account counters,
/// all 0) are both accepted; v2's retained_empty is "not counted by the
/// exporter", v3's is compared.
#[test]
fn gov5_vectors_v2_and_v3_manifest_counters() {
    for (vector, counted) in [(Gov5Vector::load(), false), (Gov5Vector::load_v3(), true)] {
        let chain = vector.chain();
        let verified = verify_bundle(&vector.bundle(), &chain).unwrap();
        assert_eq!(
            verified.manifest.extra.contains_key(EMPTY_COUNTS_COMPLETE),
            counted
        );
        let live = verified.tree.len() as u64;
        let lines = check_manifest_counts(&verified.manifest, &verified.dump, live).unwrap();
        println!("v3={counted}: {lines:?}");
        assert_eq!(lines[0], "accounts: 13, manifest 13");
        assert_eq!(lines[1], "storage_slots: 13, manifest 13");
        assert_eq!(lines[2], "qmdb_live_leaves: 26, manifest 26");
        let ending = if counted {
            "0, manifest 0"
        } else {
            "0 (not counted by the exporter)"
        };
        assert_eq!(lines.len(), 6);
        for (line, name) in lines[3..].iter().zip(EMPTY_COUNTERS) {
            assert_eq!(*line, format!("{name}: {ending}"));
        }
    }
}

// ── A storage slot named twice in one row ────────────────────────────────────

/// Rewrites the contract row's `"storage"` object as `storage` (raw JSON,
/// since a JSON value cannot hold a key twice).
fn with_raw_storage(fixture: &Fixture, storage: &str) {
    fixture.write_dump(&fixture.state);
    let contract = format!("{}", Address::repeat_byte(0xc1)).to_lowercase();
    let mut changed = 0;
    let text: String = std::fs::read_to_string(fixture.path(STATE))
        .unwrap()
        .lines()
        .map(|line| {
            if !line.to_lowercase().contains(&contract) {
                return format!("{line}\n");
            }
            let start = line.find("\"storage\":").unwrap();
            let end = start + line[start..].find('}').unwrap() + 1;
            changed += 1;
            format!("{}{storage}{}\n", &line[..start], &line[end..])
        })
        .collect();
    assert_eq!(changed, 1, "one contract row");
    std::fs::write(fixture.path(STATE), text).unwrap();
    fixture.write_manifest(|_| {});
}

/// Two values for one slot: parsing keeps one, so before the check the
/// bundle was accepted whenever the kept one was the committed one.
#[test]
fn a_storage_slot_named_twice_in_a_row_is_refused() {
    let fixture = Fixture::new(3, 1);
    let slots = fixture.state.accounts[&Address::repeat_byte(0xc1)]
        .storage
        .clone()
        .unwrap();
    let entries: Vec<String> = slots
        .iter()
        .map(|(slot, value)| format!("\"{slot}\":\"{value}\""))
        .collect();
    let good = entries.join(",");
    let (slot, value) = slots.first_key_value().unwrap();
    let wrong = B256::repeat_byte(0x77);
    let short =
        alloy_primitives::hex::encode(&slot[slot.iter().take_while(|byte| **byte == 0).count()..]);

    // The rewrite itself changes nothing: the row as it was is accepted.
    with_raw_storage(&fixture, &format!("\"storage\":{{{good}}}"));
    fixture.verify().unwrap();

    let refused = [
        // The committed value last, then first.
        format!("\"{slot}\":\"{wrong}\",{good}"),
        format!("{good},\"{slot}\":\"{wrong}\""),
        // Another slot is missing, so the number of entries is right.
        format!("\"{slot}\":\"{value}\",\"{slot}\":\"{value}\""),
        // The same value twice.
        format!("{good},\"{slot}\":\"{value}\""),
        // The same slot in its short spelling.
        format!("\"0x{short}\":\"{wrong}\",{good}"),
        // A slot the tree does not hold, zero both times.
        format!(
            "{good},\"{0}\":\"{1}\",\"{0}\":\"{1}\"",
            B256::repeat_byte(0x55),
            B256::ZERO
        ),
    ];
    let mut wrong = Vec::new();
    for storage in refused {
        with_raw_storage(&fixture, &format!("\"storage\":{{{storage}}}"));
        let outcome = fixture.verify().map(|_| "taken").map_err(|e| e.to_string());
        if !matches!(&outcome, Err(e) if e.contains("names a storage slot twice")) {
            wrong.push(format!("{storage}: {outcome:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");

    // The whole object twice is not a way around it.
    with_raw_storage(
        &fixture,
        &format!("\"storage\":{{{good}}},\"storage\":{{{good}}}"),
    );
    assert_refused(&fixture, "duplicate field");
}

/// The reader itself refuses both forms: the gov5 import checks no row
/// against a tree, so nothing after the reader would.
#[test]
fn the_reader_refuses_a_slot_named_twice_in_one_row_or_two() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(STATE);
    let root = B256::repeat_byte(9);
    let read = |rows: &[&str]| {
        let head = serde_json::json!({ "root": root });
        std::fs::write(&path, format!("{head}\n{}\n", rows.join("\n"))).unwrap();
        let mut seen = 0;
        read_dump(&path, root, DumpForm::Gov5Head, |_| {
            seen += 1;
            Ok(())
        })
        .map(|()| seen)
        .map_err(|error| error.to_string())
    };
    let a = "0x00000000000000000000000000000000000000a1";
    let b = "0x00000000000000000000000000000000000000b2";
    let row = |address: &str, storage: &str| {
        format!("{{\"address\":\"{address}\",\"balance\":\"0x1\"{storage}}}")
    };
    let one = row(a, ",\"storage\":{\"0x01\":\"0x02\"}");
    let other = row(a, ",\"storage\":{\"0x01\":\"0x03\"}");
    let twice = row(a, ",\"storage\":{\"0x01\":\"0x02\",\"0x0001\":\"0x03\"}");
    let plain = row(b, "");
    let empty = row(b, ",\"storage\":{}");
    let null = row(b, ",\"storage\":null");

    for last in [&plain, &empty, &null] {
        assert_eq!(read(&[&one, last]), Ok(2));
    }
    // The shortest spelling of slot 0 beside the full one.
    let zero = B256::ZERO;
    let shortest = row(
        a,
        &format!(",\"storage\":{{\"{zero}\":\"0x02\",\"0x\":\"0x02\"}}"),
    );
    for doubled in [&twice, &shortest] {
        let outcome = read(&[doubled]);
        assert!(
            matches!(&outcome, Err(e) if e.contains("names a storage slot twice")),
            "{outcome:?}"
        );
    }
    for rows in [[&one, &other], [&plain, &one]] {
        let error = read(&[rows[0], rows[1]]).unwrap_err();
        assert!(
            error.contains("line 3: rows must be in strictly ascending"),
            "{error}"
        );
    }
}

// ── The append position ─────────────────────────────────────────────────────

/// Writes the bundles the shared vectors are derived from into the new
/// directory `N42_APPEND_POSITION_OUT`; `make-vectors.py` makes the rest.
#[test]
#[ignore = "generator"]
fn write_append_position_states() {
    let out = std::path::PathBuf::from(std::env::var_os("N42_APPEND_POSITION_OUT").unwrap());
    std::fs::create_dir(&out).unwrap();
    std::fs::write(out.join("genesis.json"), fixture::genesis_text(4401)).unwrap();
    for (name, next_slot, zero_leaf) in [
        ("good", 0, false),
        ("zero-leaf-in-middle", 0, true),
        ("partial-dead-last-twig", 2048 + 40, false),
        ("full-dead-last-twig", 2 * 2048, false),
    ] {
        let fixture = Fixture::with_shape(
            3,
            1,
            fixture::Shape {
                chain_id: 4401,
                next_slot,
                zero_leaf,
                ..Default::default()
            },
        );
        // Block P in full: gov5's import stores it as its head block.
        let block = fixture.block_rlp(3, &Fixture::next_block_body());
        std::fs::write(fixture.path("block.rlp"), block).unwrap();
        let sha256 = sha256_file(&fixture.path("block.rlp")).unwrap();
        let tree = QmdbLeafTree::read_fmt03(fixture.qmdb.as_slice());
        let live = fixture.state.accounts.values().fold(0, |live, account| {
            live + 1 + account.storage.as_ref().map_or(0, |slots| slots.len())
        });
        if let Ok((tree, _, _)) = tree {
            assert_eq!(tree.len(), live);
        }
        let accounts = fixture.state.accounts.len();
        fixture.write_manifest(|manifest| {
            manifest.files_sha256.insert("block.rlp".to_owned(), sha256);
            manifest.extra.extend([
                ("root_label".to_owned(), serde_json::json!("post_state_root is the state after executing pivot_number; it equals header(pivot_number+1).Root (deferred depth 1); header(pivot_number).Root is the state after pivot_number-1")),
                ("anchor_domain".to_owned(), serde_json::json!("H2-v4 commit (phase 3, changesHash 0), genesis validator set, >= n-f signers")),
                ("accounts".to_owned(), serde_json::json!(accounts)),
                ("storage_slots".to_owned(), serde_json::json!(live - accounts)),
                ("qmdb_live_leaves".to_owned(), serde_json::json!(live)),
            ]);
        });
        let to = out.join(name);
        std::fs::create_dir(&to).unwrap();
        for entry in std::fs::read_dir(fixture.dir.path()).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
        }
    }
}
