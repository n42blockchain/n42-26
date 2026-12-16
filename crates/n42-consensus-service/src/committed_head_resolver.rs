//! devlog-283 step 2b: the orchestrator's committed-head resolver.
//!
//! - The marker C is loaded from `committed_head.bin` and its CommitQC is
//!   verified against the validator set before it is used. Unverifiable or
//!   unreadable on a chain with blocks: every gated vote waits.
//! - Links come from headers looked up BY HASH, and a header counts only
//!   when its encoding hashes to the hash asked for. So every link on a walk
//!   is hash-bound to its child, and the walk from a block (or from C) is
//!   hash-linked to C's block hash; nothing is looked up by height.
//! - A missing header or a walk over [`MAX_WALK`] is a wait, never an allow
//!   and never a refuse. A wait resolves later when:
//!   - the missing header arrives (proposal flow, import, or a range pull,
//!     which lands headers in the same registry/store);
//!   - or C advances, which shortens the walk.

use std::path::Path;
use std::sync::Arc;

use alloy_primitives::{B256, keccak256};
use arc_swap::ArcSwap;
use n42_consensus::committed_head::{ChainView, CommittedHeadResolver, Link, Marker, Verdict};
use n42_consensus::ValidatorSet;
use n42_consensus::protocol::quorum::{ConsensusSigningProfile, verify_commit_qc_with_profile};
use n42_primitives::consensus::QuorumCertificate;

/// The longest walk a verdict takes. It covers 64 imported blocks above C
/// and a lagging member's ancestry well beyond that; past it, wait.
pub const MAX_WALK: u64 = 1024;

/// Header links from raw header encodings looked up by hash; a header is a
/// link only when its encoding hashes to the hash asked for and decodes as
/// a gov5 native header.
pub struct HashBoundLinks<F> {
    load: F,
}

impl<F> HashBoundLinks<F>
where
    F: Fn(&B256) -> Option<Arc<[u8]>> + Send + Sync,
{
    pub fn new(load: F) -> Self {
        Self { load }
    }
}

/// The links of the process-wide native header registry and its durable
/// store.
pub fn native_header_links() -> HashBoundLinks<impl Fn(&B256) -> Option<Arc<[u8]>> + Send + Sync> {
    HashBoundLinks::new(n42_consensus::gov5_native_header_rlp)
}

impl<F> ChainView for HashBoundLinks<F>
where
    F: Fn(&B256) -> Option<Arc<[u8]>> + Send + Sync,
{
    fn link(&self, block: B256) -> Option<Link> {
        let raw = (self.load)(&block)?;
        if keccak256(&raw) != block {
            return None;
        }
        let header = n42_consensus::Gov5NativeHeader::decode(&raw).ok()?;
        Some(Link {
            parent: header.header.parent_hash,
            height: header.header.number,
        })
    }
}

/// The marker as read at start: `chain_has_blocks` is whether the node's
/// chain holds any block above genesis.
pub fn load_marker(
    vote_log_path: &Path,
    validator_set: &ValidatorSet,
    profile: ConsensusSigningProfile,
    chain_has_blocks: bool,
) -> Marker {
    match crate::persistence::load_committed_head(vote_log_path) {
        Ok(Some(qc)) => verified_marker(&qc, validator_set, profile),
        Ok(None) if !chain_has_blocks => Marker::Genesis,
        Ok(None) => {
            tracing::warn!(
                target: "n42::cl::committed_head",
                "no committed-head marker on a chain with blocks: votes wait until one is seeded or a commit is seen (devlog-283)"
            );
            Marker::Unavailable
        }
        Err(error) => {
            tracing::error!(
                target: "n42::cl::committed_head",
                %error,
                "committed-head marker unreadable: votes wait until a commit is seen (devlog-283)"
            );
            Marker::Unavailable
        }
    }
}

/// `qc` as the marker when it verifies as a CommitQC of `validator_set`
/// (zero changes hash, as written at commit), else unavailable.
pub fn verified_marker(
    qc: &QuorumCertificate,
    validator_set: &ValidatorSet,
    profile: ConsensusSigningProfile,
) -> Marker {
    match verify_commit_qc_with_profile(qc, validator_set, &B256::ZERO, profile) {
        Ok(()) => Marker::Committed {
            hash: qc.block_hash,
            view: qc.view,
        },
        Err(error) => {
            tracing::error!(
                target: "n42::cl::committed_head",
                view = qc.view,
                block_hash = %qc.block_hash,
                %error,
                "committed-head marker does not verify: votes wait (devlog-283)"
            );
            Marker::Unavailable
        }
    }
}

/// The resolver: the current marker plus hash-bound links.
pub struct MarkerResolver<L> {
    marker: ArcSwap<Marker>,
    links: L,
    max_walk: u64,
}

impl<L: ChainView + Send + Sync> MarkerResolver<L> {
    pub fn new(marker: Marker, links: L) -> Self {
        Self {
            marker: ArcSwap::from_pointee(marker),
            links,
            max_walk: MAX_WALK,
        }
    }

    pub fn marker(&self) -> Marker {
        **self.marker.load()
    }

    /// C advanced to a block this node committed (its CommitQC was verified
    /// on the commit path). Monotone by view; an unavailable marker is
    /// replaced by the first commit.
    pub fn advance(&self, hash: B256, view: u64) {
        self.marker.rcu(|current| match **current {
            Marker::Committed { view: at, .. } if at >= view => Arc::clone(current),
            _ => Arc::new(Marker::Committed { hash, view }),
        });
    }
}

impl<L> std::fmt::Debug for MarkerResolver<L> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MarkerResolver")
            .field("marker", &**self.marker.load())
            .field("max_walk", &self.max_walk)
            .finish()
    }
}

impl<L: ChainView + Send + Sync> CommittedHeadResolver for MarkerResolver<L> {
    fn verdict(&self, block: B256, parent: Option<B256>) -> Verdict {
        n42_consensus::committed_head::verdict(
            self.marker(),
            &self.links,
            block,
            parent,
            self.max_walk,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::Header;
    use n42_consensus::committed_head::{Refuse, Wait};
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// A header store keyed by whatever hash the writer chose (an
    /// unverified import could write any bytes under any key).
    #[derive(Default)]
    struct Store(Mutex<HashMap<B256, Arc<[u8]>>>);

    impl Store {
        fn put(&self, key: B256, raw: Vec<u8>) {
            self.0.lock().unwrap().insert(key, Arc::from(raw));
        }
        fn remove(&self, key: &B256) -> Option<Arc<[u8]>> {
            self.0.lock().unwrap().remove(key)
        }
    }

    fn encode(parent: B256, number: u64, salt: u64) -> Vec<u8> {
        n42_consensus::Gov5NativeHeader::from_header(Header {
            parent_hash: parent,
            number,
            timestamp: salt,
            ..Default::default()
        })
        .encode()
    }

    /// A chain of `n` headers above a genesis parent; returns their hashes
    /// (index = height).
    fn build(store: &Store, n: u64, salt: u64) -> Vec<B256> {
        let mut hashes = vec![B256::ZERO];
        for height in 1..=n {
            let raw = encode(hashes[height as usize - 1], height, salt);
            let hash = keccak256(&raw);
            store.put(hash, raw);
            hashes.push(hash);
        }
        hashes
    }

    fn resolver(store: Arc<Store>, marker: Marker) -> MarkerResolver<impl ChainView + Send + Sync> {
        MarkerResolver::new(
            marker,
            HashBoundLinks::new(move |hash: &B256| store.0.lock().unwrap().get(hash).cloned()),
        )
    }

    fn at(hashes: &[B256], height: usize) -> Marker {
        Marker::Committed {
            hash: hashes[height],
            view: height as u64,
        }
    }

    /// Coordinator condition (2): a header stored under a hash it does not
    /// hash to is not a link, so a forged ancestry written into the store
    /// cannot make a fork pass, and C's own height cannot be faked.
    #[test]
    fn links_are_hash_bound_to_the_hash_asked_for() {
        let store = Arc::new(Store::default());
        let main = build(&store, 12, 1);
        let fork = build(&store, 12, 2);
        let resolver = resolver(store.clone(), at(&main, 8));
        assert_eq!(resolver.verdict(main[12], None), Verdict::Allow);
        assert_eq!(
            resolver.verdict(fork[12], None),
            Verdict::Refuse(Refuse::ConflictsWithHead)
        );
        // Overwrite the fork's height-9 entry with a header claiming C as
        // its parent: the bytes do not hash to that key, so the link is
        // missing and the fork waits; it never becomes an allow.
        store.put(fork[9], encode(main[8], 9, 3));
        assert_eq!(
            resolver.verdict(fork[12], None),
            Verdict::Wait(Wait::MissingLink)
        );
        // C's own header replaced by one at another height: C's height is
        // unknown, so everything waits.
        store.put(main[8], encode(main[7], 3, 1));
        assert_eq!(
            resolver.verdict(main[12], None),
            Verdict::Wait(Wait::HeadUnknown)
        );
    }

    /// Coordinator condition (1): a missing header or a walk past the bound
    /// waits; the wait resolves when the header arrives (a range pull) or C
    /// advances.
    #[test]
    fn missing_headers_and_long_walks_wait_and_resolve_later() {
        let store = Arc::new(Store::default());
        let main = build(&store, MAX_WALK + 40, 1);
        let resolver = resolver(store.clone(), at(&main, 10));
        let raw = store.remove(&main[20]).unwrap();
        assert_eq!(
            resolver.verdict(main[30], None),
            Verdict::Wait(Wait::MissingLink)
        );
        store.put(main[20], raw.to_vec());
        assert_eq!(resolver.verdict(main[30], None), Verdict::Allow);

        let top = main.len() - 1;
        assert_eq!(
            resolver.verdict(main[top], None),
            Verdict::Wait(Wait::WalkTooLong)
        );
        resolver.advance(main[40], 40);
        assert_eq!(resolver.verdict(main[top], None), Verdict::Allow);
    }

    #[test]
    fn the_marker_only_moves_up() {
        let store = Arc::new(Store::default());
        let main = build(&store, 20, 1);
        let resolver = resolver(store, Marker::Unavailable);
        assert_eq!(
            resolver.verdict(main[5], None),
            Verdict::Wait(Wait::MarkerUnavailable)
        );
        resolver.advance(main[10], 10);
        resolver.advance(main[7], 7);
        assert_eq!(resolver.marker(), at(&main, 10));
        assert_eq!(resolver.verdict(main[5], None), Verdict::Allow);
    }

    fn identity() -> n42_network::h2_v4::H2V4ChainIdentity {
        n42_network::h2_v4::H2V4ChainIdentity {
            chain_id: 1143,
            genesis_hash: B256::repeat_byte(0x43),
        }
    }

    fn key(i: u8) -> n42_primitives::BlsSecretKey {
        n42_primitives::BlsSecretKey::key_gen(&[i + 1; 32]).unwrap()
    }

    fn set() -> ValidatorSet {
        let validators: Vec<_> = (0..4u8)
            .map(|i| n42_chainspec::ValidatorInfo {
                address: alloy_primitives::Address::with_last_byte(i),
                bls_public_key: key(i).public_key(),
                p2p_peer_id: None,
            })
            .collect();
        ValidatorSet::new(&validators, 1)
    }

    /// A CommitQC (H2-v4 Commit domain, zero changes hash) by members 1..4.
    fn commit_qc(view: u64, block: B256) -> QuorumCertificate {
        let message = n42_primitives::consensus::h2_v4_commit_signing_message(
            identity(),
            view,
            block,
            B256::ZERO,
        );
        let signatures: Vec<_> = (1..4).map(|i| key(i).sign_h2_v4(&message)).collect();
        let refs: Vec<_> = signatures.iter().collect();
        QuorumCertificate {
            view,
            block_hash: block,
            aggregate_signature: n42_primitives::bls::AggregateSignature::aggregate(&refs).unwrap(),
            signers: (0..4).map(|i| i != 0).collect(),
        }
    }

    #[test]
    fn a_marker_that_does_not_verify_is_unavailable() {
        let set = set();
        let profile = ConsensusSigningProfile::H2V4(identity());
        let block = B256::repeat_byte(0x42);
        let mut qc = commit_qc(9, block);
        assert_eq!(
            verified_marker(&qc, &set, profile),
            Marker::Committed {
                hash: block,
                view: 9
            }
        );
        qc.block_hash = B256::repeat_byte(0x43);
        assert_eq!(verified_marker(&qc, &set, profile), Marker::Unavailable);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        assert_eq!(load_marker(&path, &set, profile, false), Marker::Genesis);
        assert_eq!(load_marker(&path, &set, profile, true), Marker::Unavailable);
        std::fs::write(
            crate::persistence::committed_head_path(&path),
            crate::persistence::encode_committed_head(&commit_qc(9, block)).unwrap(),
        )
        .unwrap();
        assert_eq!(
            load_marker(&path, &set, profile, true),
            Marker::Committed {
                hash: block,
                view: 9
            }
        );
        std::fs::write(crate::persistence::committed_head_path(&path), b"N42C junk").unwrap();
        assert_eq!(
            load_marker(&path, &set, profile, false),
            Marker::Unavailable
        );
    }
}
