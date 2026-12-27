//! The Profile-1 header gate on reth's own intake paths.
//!
//! The orchestrator admits every block it imports through
//! [`Profile1ImportGate`](crate::profile1_header::Profile1ImportGate). Blocks
//! can also reach reth without the orchestrator: an authenticated Engine API
//! `newPayload`, a block the engine downloads after a `forkchoiceUpdated` to
//! an unknown head, devp2p pipeline / backfill sync and the file client.
//! reth runs `N42Consensus::validate_header_against_parent` on each of them,
//! and [`Profile1ConsensusGate`] is what that hook runs on a Profile-1 chain:
//! the same [`validate_profile1_header`](crate::profile1_header::validate_profile1_header)
//! rules (B1-B4, B8-B10, B13, B14, A23), against the parent reth holds.
//!
//! Two differences from the orchestrator's gate, both because reth caches a
//! refusal as an invalid block:
//! - B1 ancestry is walked over the parent and the native-header registry; a
//!   walk that reaches a header this node does not hold is undecided and the
//!   QC is not refused for it (the QC itself is still verified as a
//!   commit-domain quorum of the genesis set). The orchestrator's gate keeps
//!   the full walk with a retryable refusal.
//! - There is no clock: like catch-up and journal replay, this is import, not
//!   a live acceptance point (B4's live bound stays with the orchestrator).

use alloy_consensus::Header;
use alloy_primitives::B256;
use n42_chainspec::profile1::{Profile1Config, Profile1Header};
use n42_consensus::{LeaderSchedule, Profile1GateRefusal, Profile1HeaderCheck, ValidatorSet};
use n42_network::h2_v4::H2V4ChainIdentity;

use crate::profile1_header::{
    B1Ancestry, Profile1HeaderRules, Profile1ParentLink, Profile1Refusal, Profile1SlotGrid,
    b1_ancestry_by, log_profile1_refusal, profile1_header_view, validate_profile1_header_on_link,
};

/// The metric / log label of this intake point.
const PATH: &str = "reth_consensus";

/// [`validate_profile1_header`](crate::profile1_header::validate_profile1_header)
/// for reth's consensus hook ([`Profile1HeaderCheck`]). Stateless apart from
/// the chain's rules; ancestors are read from the native-header registry.
#[derive(Debug)]
pub struct Profile1ConsensusGate {
    identity: H2V4ChainIdentity,
    validators: ValidatorSet,
    schedule: LeaderSchedule,
    gas_limit: u64,
    grid: Profile1SlotGrid,
}

impl Profile1ConsensusGate {
    /// The gate of the chain `config` describes, whose genesis header is
    /// `genesis`. The validator set is the genesis set (AM5).
    pub fn new(config: &Profile1Config, genesis: &Profile1Header) -> Result<Self, String> {
        let validators = ValidatorSet::try_new(&config.validator_infos(), config.fault_tolerance())
            .map_err(|error| error.to_string())?;
        let schedule = LeaderSchedule::resolve_profile1(config, None, None)
            .map_err(|error| error.to_string())?
            .schedule;
        Ok(Self {
            identity: H2V4ChainIdentity {
                chain_id: config.chain_id,
                genesis_hash: genesis.hash(),
            },
            validators,
            schedule,
            gas_limit: config.gas_limit,
            grid: Profile1SlotGrid::new(genesis.header.timestamp, config.block_interval_ms),
        })
    }

    /// The gate of `genesis` when it declares a Profile-1 chain, `None` for
    /// any other chain. A Profile-1 genesis whose config or genesis header
    /// does not resolve is an error.
    pub fn from_genesis(genesis: &alloy_genesis::Genesis) -> Result<Option<Self>, String> {
        if !n42_chainspec::profile1::genesis_declares_profile(genesis) {
            return Ok(None);
        }
        let config = Profile1Config::from_genesis(genesis).map_err(|error| error.to_string())?;
        let header = n42_chainspec::profile1::profile1_genesis_header(genesis, &config)
            .map_err(|error| error.to_string())?;
        Self::new(&config, &header).map(Some)
    }

    /// The H2-v4 identity QCs are checked in.
    pub const fn identity(&self) -> H2V4ChainIdentity {
        self.identity
    }

    /// Checks `header`, which reth holds under `hash`, against `parent`, held
    /// under `parent_hash`.
    pub fn check(
        &self,
        header: &Header,
        hash: B256,
        parent: &Header,
        parent_hash: B256,
    ) -> Result<(), Profile1Refusal> {
        // B10-B12: reth's header lacks element 24 (mobileRegistryRoot). It is
        // the remembered header's, or zero (the only root a Profile-1 chain
        // has today), exactly as newPayload binds it; the 24-element encoding
        // must then hash to the hash reth holds the block under. A block reth
        // sealed with its own (Ethereum) header hash - devp2p, the file
        // client - is not a Profile-1 block and stops here.
        let mobile_registry_root = n42_consensus::remembered_profile1_header(&hash)
            .map_or(B256::ZERO, |known| known.mobile_registry_root);
        let header = Profile1Header {
            header: header.clone(),
            mobile_registry_root,
        };
        let encoded = header.hash();
        if encoded != hash {
            return Err(Profile1Refusal::Layout(format!(
                "block {hash} is not held under its Profile-1 header hash {encoded}"
            )));
        }
        // The parent is reth's, under the hash reth holds it by; its view is
        // read from its extra data (genesis: view 0).
        let parent_view = profile1_header_view(&Profile1Header {
            header: parent.clone(),
            mobile_registry_root: B256::ZERO,
        })?;
        let link = Profile1ParentLink {
            hash: parent_hash,
            number: parent.number,
            timestamp: parent.timestamp,
            gas_limit: parent.gas_limit,
            gas_used: parent.gas_used,
            base_fee: parent.base_fee_per_gas,
        };
        let genesis_hash = self.identity.genesis_hash;
        let lookup = |cursor: &B256| {
            if *cursor == parent_hash {
                Some((parent.number, parent.parent_hash))
            } else if *cursor == genesis_hash {
                Some((0, B256::ZERO))
            } else {
                n42_consensus::remembered_profile1_header(cursor)
                    .map(|known| (known.header.number, known.header.parent_hash))
            }
        };
        let is_ancestor = |target: B256| match b1_ancestry_by(lookup, parent_hash, target) {
            B1Ancestry::Ancestor => true,
            B1Ancestry::NotAncestor => false,
            B1Ancestry::Undecided(missing) => {
                metrics::counter!("n42_profile1_reth_gate_ancestry_undecided_total").increment(1);
                tracing::debug!(
                    target: "n42::profile1",
                    %hash,
                    qc_block = %target,
                    %missing,
                    "profile 1: QC ancestry undecided on a reth intake path; the QC is verified, its ancestry not refused"
                );
                true
            }
        };
        let rules = Profile1HeaderRules {
            identity: self.identity,
            validators: &self.validators,
            schedule: self.schedule,
            gas_limit: self.gas_limit,
            grid: self.grid,
        };
        validate_profile1_header_on_link(&header, &link, parent_view, &rules, is_ancestor)?;
        Ok(())
    }
}

/// The hook's form of a [`Profile1ConsensusGate::check`] refusal. `check`
/// refuses with `Layout` only where reth's header, completed with the
/// remembered (or zero) `mobileRegistryRoot`, does not hash to the hash reth
/// holds it under: that block is unbound, not judged, and retryable once its
/// header is remembered. Every other refusal is a rule's and permanent.
fn gate_refusal(refusal: &Profile1Refusal) -> Profile1GateRefusal {
    match refusal {
        Profile1Refusal::Layout(_) => Profile1GateRefusal::Unbound(refusal.to_string()),
        _ => Profile1GateRefusal::Invalid(refusal.to_string()),
    }
}

impl Profile1HeaderCheck for Profile1ConsensusGate {
    fn check_header_against_parent(
        &self,
        header: &Header,
        hash: B256,
        parent: &Header,
        parent_hash: B256,
    ) -> Result<(), Profile1GateRefusal> {
        let started = std::time::Instant::now();
        let verdict = self.check(header, hash, parent, parent_hash);
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        metrics::histogram!("n42_profile1_reth_gate_ms").record(elapsed_ms);
        tracing::debug!(
            target: "n42::profile1::reth_gate",
            number = header.number,
            %hash,
            elapsed_ms,
            admitted = verdict.is_ok(),
            "profile 1 reth header gate"
        );
        verdict.map_err(|refusal| {
            log_profile1_refusal(hash, PATH, &refusal);
            gate_refusal(&refusal)
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use alloy_primitives::hex;
    use n42_chainspec::profile1::profile1_chain_spec;
    use serde_json::Value;
    use std::path::Path;

    fn testdata(file: &str) -> Value {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../n42-chainspec/testdata/profile1/V1")
            .join(file);
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn decode(value: &Value) -> Profile1Header {
        Profile1Header::decode(&hex::decode(value.as_str().unwrap()).unwrap()).unwrap()
    }

    struct Fixture {
        vector: Value,
        gate: Profile1ConsensusGate,
        genesis: Profile1Header,
        block1: Profile1Header,
        block2: Profile1Header,
    }

    fn fixture() -> Fixture {
        let (_, config, genesis) = profile1_chain_spec(&testdata("genesis_8s.json")).unwrap();
        let vector = testdata("header_profile_v1.json");
        Fixture {
            gate: Profile1ConsensusGate::new(&config, &genesis).unwrap(),
            block1: decode(&vector["headers"][0]["rlp"]),
            block2: decode(&vector["headers"][1]["rlp"]),
            vector,
            genesis,
        }
    }

    fn check(
        gate: &Profile1ConsensusGate,
        header: &Profile1Header,
        parent: &Profile1Header,
    ) -> Result<(), Profile1Refusal> {
        gate.check(&header.header, header.hash(), &parent.header, parent.hash())
    }

    /// V1's blocks pass under their Profile-1 hashes; block 2's QC names its
    /// parent, so B1 ancestry is decided without any registry.
    #[test]
    fn v1_blocks_pass_the_reth_gate() {
        let f = fixture();
        check(&f.gate, &f.block1, &f.genesis).unwrap();
        check(&f.gate, &f.block2, &f.block1).unwrap();
    }

    /// Every V1 import refusal (the decodable ones; a layout the decoder
    /// cannot read never binds to a Profile-1 hash) is refused by the reth
    /// gate as by the orchestrator's.
    #[test]
    fn every_v1_import_refusal_is_refused_by_the_reth_gate() {
        let f = fixture();
        let mut refused = 0;
        for refusal in f.vector["refusals"].as_array().unwrap() {
            if refusal["check"] != "import" {
                continue;
            }
            let name = refusal["name"].as_str().unwrap();
            let raw = hex::decode(refusal["rlp"].as_str().unwrap()).unwrap();
            let Ok(header) = Profile1Header::decode(&raw) else {
                continue;
            };
            // A refusal that is also a block 2 variant on a forged parent is
            // checked against block 1 as the vector says.
            let error = check(&f.gate, &header, &f.block1).expect_err(name);
            eprintln!("{name}: {error}");
            refused += 1;
        }
        assert!(
            refused >= 20,
            "the decodable V1 import refusals were checked: {refused}"
        );
    }

    /// B10 and a single header field: a block whose slotNumber is not its
    /// number, or whose difficulty is not zero, resealed by its own leader,
    /// is refused with the rule's id.
    #[test]
    fn slot_number_and_header_field_refusals() {
        let f = fixture();
        let signer = f.vector["headers"][1]["signerIndex"].as_u64().unwrap() as usize;
        let key: [u8; 32] = hex::decode(
            f.vector["validators"][signer]["blsSecretKey"]
                .as_str()
                .unwrap()
                .trim_start_matches("0x"),
        )
        .unwrap()
        .try_into()
        .unwrap();
        let key = n42_primitives::BlsSecretKey::from_bytes(&key).unwrap();
        for (rule, tamper) in [
            (
                "B10",
                (|h: &mut Header| h.slot_number = Some(h.number + 1)) as fn(&mut Header),
            ),
            ("B3", |h: &mut Header| {
                h.difficulty = alloy_primitives::U256::from(1)
            }),
            ("A23", |h: &mut Header| h.gas_limit += 1),
        ] {
            let mut header = f.block2.clone();
            tamper(&mut header.header);
            header.seal(&key).unwrap();
            match check(&f.gate, &header, &f.block1) {
                Err(Profile1Refusal::Invalid(invalid)) => assert_eq!(invalid.rule(), rule),
                other => panic!("{rule}: {other:?}"),
            }
        }
    }

    /// A header reth sealed with its own hash (devp2p, file import) is not a
    /// Profile-1 block, even when its fields are block 2's.
    #[test]
    fn a_header_under_its_ethereum_hash_is_refused() {
        let f = fixture();
        let ethereum = alloy_primitives::keccak256(alloy_rlp::encode(&f.block2.header));
        assert_ne!(ethereum, f.block2.hash());
        let refused = f
            .gate
            .check(
                &f.block2.header,
                ethereum,
                &f.block1.header,
                f.block1.hash(),
            )
            .unwrap_err();
        assert!(matches!(refused, Profile1Refusal::Layout(_)), "{refused:?}");
    }

    /// A block on `parent` for `view`, built from block 2's fields by the
    /// view's leader: carries a commit-domain QC for `qc` (view, block)
    /// signed by validators 0-2, or none.
    fn child(
        f: &Fixture,
        gate: &Profile1ConsensusGate,
        parent: &Profile1Header,
        view: u64,
        qc: Option<(u64, B256)>,
    ) -> Profile1Header {
        use n42_primitives::bls::AggregateSignature;
        let key = |index: usize| {
            let bytes: [u8; 32] = hex::decode(
                f.vector["validators"][index]["blsSecretKey"]
                    .as_str()
                    .unwrap()
                    .trim_start_matches("0x"),
            )
            .unwrap()
            .try_into()
            .unwrap();
            n42_primitives::BlsSecretKey::from_bytes(&bytes).unwrap()
        };
        let qc_wire = qc.map_or_else(Vec::new, |(qc_view, block_hash)| {
            let message = n42_network::h2_v4::commit_signing_message(
                gate.identity,
                qc_view,
                block_hash,
                B256::ZERO,
            );
            let signatures: Vec<_> = (0..3).map(|i| key(i).sign_h2_v4(&message)).collect();
            let refs: Vec<_> = signatures.iter().collect();
            let n = gate.validators.len() as usize;
            let mut bitmap = (n as u16).to_le_bytes().to_vec();
            bitmap.resize(2 + n.div_ceil(8), 0);
            bitmap[2] |= 0b111;
            n42_network::h2_wire::encode_h2_qc(&n42_network::h2_wire::H2QuorumCertificate {
                view: qc_view,
                block_hash,
                aggregate_signature: AggregateSignature::aggregate(&refs)
                    .unwrap()
                    .to_bytes()
                    .to_vec(),
                signers_bitmap: bitmap,
            })
            .unwrap()
        });
        let leader = n42_consensus::leader_index(
            view,
            u64::from(gate.validators.len()),
            gate.schedule.tenure,
        );
        let mut header = f.block2.clone();
        let h = &mut header.header;
        h.parent_hash = parent.hash();
        h.number = parent.header.number + 1;
        h.slot_number = Some(h.number);
        h.timestamp = parent.header.timestamp + 8;
        h.base_fee_per_gas = Some(alloy_eips::eip1559::calc_next_block_base_fee(
            parent.header.gas_used,
            parent.header.gas_limit,
            parent.header.base_fee_per_gas.unwrap(),
            alloy_eips::eip1559::BaseFeeParams::ethereum(),
        ));
        h.beneficiary = *gate.validators.get_address(leader).unwrap();
        h.extra_data = n42_chainspec::profile1::profile1_extra(view, &qc_wire);
        header.seal(&key(leader as usize)).unwrap();
        header
    }

    /// (a) The validator set and leader schedule do not change at an epoch
    /// boundary on Profile 1 (AM5; `epochLength` only numbers view ranges):
    /// on a genesis with `epochLength` 3, a chain through epochs 0-4 with a
    /// skipped view on a boundary (a timeout) is admitted by the reth gate
    /// and by the orchestrator's import gate, block for block, and the
    /// engine's epoch manager (fixed membership) names the same set and the
    /// same leader for every view.
    #[test]
    fn a_chain_across_epoch_boundaries_passes_both_gates() {
        let f = fixture();
        let mut genesis_json = testdata("genesis_8s.json");
        genesis_json["config"]["hotstuff"]["epochLength"] = Value::from(3);
        let (_, config, genesis) = profile1_chain_spec(&genesis_json).unwrap();
        assert_eq!(config.epoch_length, 3);
        assert!(
            config.committee_pool.pool_size > 0,
            "the genesis has a committee pool"
        );
        let gate = Profile1ConsensusGate::new(&config, &genesis).unwrap();
        let mut import =
            crate::profile1_header::Profile1ImportGate::new(&config, genesis.clone()).unwrap();
        let mut epochs = n42_consensus::EpochManager::with_epoch_length(gate.validators.clone(), 3);
        epochs.set_fixed_membership(true);

        // Views 1-13; view 8 times out, so view 9 is the first block of
        // epoch 2 after a skipped view and carries the QC of view 7.
        let views = [1, 2, 3, 4, 5, 6, 7, 9, 10, 11, 12, 13];
        let mut parent = genesis.clone();
        let mut parent_view = 0;
        for view in views {
            while epochs.epoch_for_view(view) > epochs.current_epoch() {
                assert!(
                    epochs.carry_epoch_forward(),
                    "an unstaged boundary at view {view}"
                );
            }
            let set = epochs.validator_set_for_view(view);
            assert_eq!(set.len(), gate.validators.len(), "view {view}");
            for index in 0..set.len() {
                assert_eq!(
                    set.get_address(index).unwrap(),
                    gate.validators.get_address(index).unwrap(),
                    "view {view}"
                );
            }
            assert_eq!(
                n42_consensus::LeaderSelector::leader_for_view_with_tenure(
                    view,
                    set,
                    gate.schedule.tenure
                ),
                n42_consensus::leader_index(view, u64::from(set.len()), gate.schedule.tenure),
                "view {view}"
            );
            let qc = (parent_view > 0).then(|| (parent_view, parent.hash()));
            let block = child(&f, &gate, &parent, view, qc);
            check(&gate, &block, &parent)
                .unwrap_or_else(|refusal| panic!("reth gate, view {view}: {refusal}"));
            import
                .admit(block.clone())
                .unwrap_or_else(|refusal| panic!("import gate, view {view}: {refusal}"));
            parent = block;
            parent_view = view;
        }
        assert_eq!(epochs.current_epoch(), 4);
        assert_eq!(parent.header.number, views.len() as u64);
    }

    /// `length` blocks from view 1 on, of which the first alone is certified:
    /// every later one carries its QC.
    pub(crate) fn stalled_chain(length: u64) -> Vec<Profile1Header> {
        let f = fixture();
        let (_, _, genesis) = profile1_chain_spec(&testdata("genesis_8s.json")).unwrap();
        let mut chain = vec![child(&f, &f.gate, &genesis, 1, None)];
        for view in 2..=length {
            let qc = Some((1, chain[0].hash()));
            chain.push(child(&f, &f.gate, chain.last().unwrap(), view, qc));
        }
        chain
    }

    /// `length` linked headers above genesis, unsealed: for a gate that is seeded with them.
    pub(crate) fn linked_chain(length: u64) -> Vec<Profile1Header> {
        let f = fixture();
        let mut parent = f.genesis.clone();
        (1..=length)
            .map(|number| {
                let mut header = f.block2.clone();
                header.header.parent_hash = parent.hash();
                header.header.number = number;
                header.header.timestamp = parent.header.timestamp + 8;
                header.header.extra_data = n42_chainspec::profile1::profile1_extra(number, &[]);
                parent = header.clone();
                header
            })
            .collect()
    }

    /// A sealed block on `parent` with the CommitQC of `certified`; with `forged` the
    /// certificate names that block and is signed for another one.
    pub(crate) fn child_with_qc(
        parent: &Profile1Header,
        certified: &Profile1Header,
        forged: bool,
    ) -> Profile1Header {
        let f = fixture();
        let view = parent.header.number + 1;
        let signed = if forged {
            B256::repeat_byte(0x55)
        } else {
            certified.hash()
        };
        let qc = Some((certified.header.number, signed));
        let mut header = child(&f, &f.gate, parent, view, qc);
        if forged {
            let mut qc = n42_network::h2_wire::decode_h2_qc(header.extra().unwrap().qc).unwrap();
            qc.block_hash = certified.hash();
            let wire = n42_network::h2_wire::encode_h2_qc(&qc).unwrap();
            header.header.extra_data = n42_chainspec::profile1::profile1_extra(view, &wire);
            let leader = n42_consensus::leader_index(view, 4, f.gate.schedule.tenure) as usize;
            let key: [u8; 32] = hex::decode(
                f.vector["validators"][leader]["blsSecretKey"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap()
            .try_into()
            .unwrap();
            header
                .seal(&n42_primitives::BlsSecretKey::from_bytes(&key).unwrap())
                .unwrap();
        }
        header
    }

    /// The import gate's walk to a QC's block goes on through headers that
    /// only the store has: with them it refuses a QC of another branch, without
    /// them it is undecided and the header is admitted.
    #[test]
    fn the_ancestry_walk_goes_on_through_stored_headers() {
        static STORED: std::sync::OnceLock<Vec<Profile1Header>> = std::sync::OnceLock::new();
        let (_, config, genesis) = profile1_chain_spec(&testdata("genesis_8s.json")).unwrap();
        let chain = stalled_chain(3);
        let parent = chain.last().unwrap().clone();
        let f = fixture();
        let tip = child(&f, &f.gate, &parent, 4, Some((1, chain[0].hash())));
        let elsewhere = child(&f, &f.gate, &parent, 4, Some((1, B256::repeat_byte(0x77))));
        STORED.set(chain).unwrap();
        let admit = |tip: &Profile1Header, executed: fn(&B256) -> Option<Profile1Header>| {
            let mut gate =
                crate::profile1_header::Profile1ImportGate::new(&config, genesis.clone())
                    .unwrap()
                    .with_stored(executed);
            gate.seed(parent.clone());
            gate.admit(tip.clone())
        };
        let stored: fn(&B256) -> Option<Profile1Header> = |hash| {
            STORED.get().unwrap().iter().find(|header| header.hash() == *hash).cloned()
        };
        assert_eq!(admit(&tip, stored).unwrap(), tip.hash());
        let refused = admit(&elsewhere, stored).unwrap_err();
        assert!(
            refused.is_permanent() && refused.to_string().contains("not an ancestor"),
            "{refused}"
        );
        for header in [&tip, &elsewhere] {
            assert_eq!(admit(header, |_| None).unwrap(), header.hash());
        }
    }

    /// The hook's verdicts: a header reth holds under a hash it does not
    /// bind to (here its Ethereum hash; equally a non-zero
    /// `mobileRegistryRoot` not remembered yet) is `Unbound`, retryable; a
    /// rule refusal (a forged seal, a QC that is not a quorum) is `Invalid`.
    #[test]
    fn only_an_unbound_header_is_a_retryable_refusal() {
        let f = fixture();
        let hook = |header: &Profile1Header, hash: B256| {
            f.gate.check_header_against_parent(
                &header.header,
                hash,
                &f.block1.header,
                f.block1.hash(),
            )
        };
        let ethereum = alloy_primitives::keccak256(alloy_rlp::encode(&f.block2.header));
        assert!(matches!(
            hook(&f.block2, ethereum),
            Err(Profile1GateRefusal::Unbound(_))
        ));
        assert_eq!(hook(&f.block2, f.block2.hash()), Ok(()));

        // A seal by another validator (B2).
        let other = (f.vector["headers"][1]["signerIndex"].as_u64().unwrap() as usize + 1) % 4;
        let key: [u8; 32] = hex::decode(
            f.vector["validators"][other]["blsSecretKey"]
                .as_str()
                .unwrap()
                .trim_start_matches("0x"),
        )
        .unwrap()
        .try_into()
        .unwrap();
        let mut forged = f.block2.clone();
        forged
            .seal(&n42_primitives::BlsSecretKey::from_bytes(&key).unwrap())
            .unwrap();
        match hook(&forged, forged.hash()) {
            Err(Profile1GateRefusal::Invalid(reason)) => assert!(reason.contains("B2"), "{reason}"),
            other => panic!("forged seal: {other:?}"),
        }

        // A QC signed by one validator only (B1): built by the chain helper
        // on a gate whose leader signs, then with the QC's signers cut.
        let qc_view = 1;
        let mut short_qc = child(&f, &f.gate, &f.block1, 2, Some((qc_view, f.block1.hash())));
        let extra = short_qc.extra().unwrap();
        let mut qc = n42_network::h2_wire::decode_h2_qc(extra.qc).unwrap();
        qc.signers_bitmap[2] = 0b1;
        let wire = n42_network::h2_wire::encode_h2_qc(&qc).unwrap();
        short_qc.header.extra_data = n42_chainspec::profile1::profile1_extra(2, &wire);
        let leader = n42_consensus::leader_index(2, 4, f.gate.schedule.tenure) as usize;
        let key: [u8; 32] = hex::decode(
            f.vector["validators"][leader]["blsSecretKey"]
                .as_str()
                .unwrap()
                .trim_start_matches("0x"),
        )
        .unwrap()
        .try_into()
        .unwrap();
        short_qc
            .seal(&n42_primitives::BlsSecretKey::from_bytes(&key).unwrap())
            .unwrap();
        match hook(&short_qc, short_qc.hash()) {
            Err(Profile1GateRefusal::Invalid(reason)) => assert!(reason.contains("QC"), "{reason}"),
            other => panic!("short QC: {other:?}"),
        }
    }

    /// Not a Profile-1 genesis: no gate.
    #[test]
    fn no_gate_for_other_chains() {
        let genesis: alloy_genesis::Genesis =
            serde_json::from_str(r#"{"config":{"chainId":1},"alloc":{}}"#).unwrap();
        assert!(
            Profile1ConsensusGate::from_genesis(&genesis)
                .unwrap()
                .is_none()
        );
    }
}
