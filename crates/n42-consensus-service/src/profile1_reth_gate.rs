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
use n42_consensus::{LeaderSchedule, Profile1HeaderCheck, ValidatorSet};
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

impl Profile1HeaderCheck for Profile1ConsensusGate {
    fn check_header_against_parent(
        &self,
        header: &Header,
        hash: B256,
        parent: &Header,
        parent_hash: B256,
    ) -> Result<(), String> {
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
            refusal.to_string()
        })
    }
}

#[cfg(test)]
mod tests {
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
