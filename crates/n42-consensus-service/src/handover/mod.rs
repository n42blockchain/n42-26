//! The handover file: what a validator's key has signed, the lock it holds and the highest
//! commit it knows, written when the member moves from one directory to another.
//!
//! [`format`] is the file itself, [`verify`] its checks for one member, [`export`] writes it. The file can raise a
//! vote floor and a lock and does nothing else.

pub mod export;
pub mod format;
pub mod seal;
pub mod start;
pub mod verify;

#[cfg(test)]
mod export_tests;
#[cfg(test)]
mod start_tests;
#[cfg(test)]
mod tests;

use alloy_primitives::B256;
use n42_consensus::protocol::quorum::{
    ConsensusSigningProfile, verify_commit_qc_with_profile, verify_qc_with_profile,
};
use n42_consensus::{LeaderSchedule, ValidatorSet};
use n42_primitives::consensus::QuorumCertificate;
use sha2::{Digest, Sha256};
use std::path::PathBuf;

pub use format::{Domain, Handover, HandoverFile};
pub use verify::{Commit, Verified};

/// The member that takes a file or gives one. All of it comes from the genesis and the
/// member's index; no secret key is needed.
#[derive(Clone, Debug)]
pub struct Member {
    pub chain_id: u64,
    pub genesis_hash: B256,
    pub signing: ConsensusSigningProfile,
    /// In the order of a certificate's bitmap.
    pub validators: ValidatorSet,
    pub index: u32,
    pub schedule: LeaderSchedule,
    /// Views in an epoch, 0 for a chain without epochs.
    pub epoch_length: u64,
    pub profile1: bool,
}

impl Member {
    /// The member's compressed public key.
    pub fn public_key(&self) -> Result<[u8; 48], HandoverError> {
        match self.validators.get_public_key(self.index) {
            Ok(key) => Ok(key.to_bytes()),
            Err(_) => Err(HandoverError::NoSuchMember {
                index: self.index,
                members: self.validators.len(),
            }),
        }
    }

    /// SHA-256 over `n42-validator-set-v1`, the chain id (u64), the genesis hash, the number
    /// of members (u32) and their compressed keys in order; integers are big-endian.
    pub fn validator_set_hash(&self) -> B256 {
        let mut hash = Sha256::new();
        hash.update(b"n42-validator-set-v1");
        hash.update(self.chain_id.to_be_bytes());
        hash.update(self.genesis_hash);
        hash.update(self.validators.len().to_be_bytes());
        for key in self.validators.all_public_keys() {
            hash.update(key.to_bytes());
        }
        B256::from_slice(&hash.finalize())
    }

    /// The epoch of `view` by the genesis' epoch length, also where one set is fixed.
    pub fn epoch(&self, view: u64) -> u64 {
        (view.saturating_sub(1))
            .checked_div(self.epoch_length)
            .unwrap_or(0)
    }

    /// The view entered by a timeout certificate of `view`.
    pub fn view_after_tc(&self, view: u64) -> u64 {
        self.schedule.view_after_tc(view, self.epoch_length)
    }

    /// The domain in which `qc` verifies; it has to be exactly one.
    pub fn domain_of(&self, qc: &QuorumCertificate) -> Result<Domain, HandoverError> {
        let prepare = verify_qc_with_profile(qc, &self.validators, self.signing);
        let commit = verify_commit_qc_with_profile(qc, &self.validators, &B256::ZERO, self.signing);
        match (prepare, commit) {
            (Ok(()), Err(_)) => Ok(Domain::Prepare),
            (Err(_), Ok(())) => Ok(Domain::Commit),
            (Ok(()), Ok(())) => Err(HandoverError::Certificate {
                view: qc.view,
                reason: "it verifies in both domains".to_owned(),
            }),
            (Err(error), Err(_)) => Err(HandoverError::Certificate {
                view: qc.view,
                reason: error.to_string(),
            }),
        }
    }
}

/// Why a file is not taken.
#[derive(Debug, thiserror::Error)]
pub enum HandoverError {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("member index {index}: the validator set has {members} members")]
    NoSuchMember { index: u32, members: u32 },
    #[error("not a handover file: {0}")]
    Format(String),
    #[error(
        "this handover file comes from a member that halted on a block its own execution layer \
         refused (halted_execution: {0}). This version does not take such a file; nothing was \
         written and nothing is signed"
    )]
    Halted(String),
    #[error("the handover file is not for this member: {field} is {there}, here it is {here}")]
    Foreign {
        field: &'static str,
        there: String,
        here: String,
    },
    #[error("the certificate of view {view} does not verify: {reason}")]
    Certificate { view: u64, reason: String },
    #[error("the lock in the handover file: {0}")]
    Lock(String),
    #[error("the commit in the handover file: {0}")]
    Commit(String),
    #[error("block {hash} of the handover file: {reason}")]
    Block { hash: B256, reason: String },
    #[error("no handover from this directory: {0}")]
    NotWhole(String),
    #[error(
        "no handover from this directory: it shows no signature of this member's key, and an \
         empty record does not say that there was none. The way out is a new directory with a \
         vote floor above every view the key may have signed in"
    )]
    NoSignature,
    #[error("no handover from this directory: {0}")]
    Logs(String),
    #[error(
        "no handover from this directory: it gave the file of SHA-256 {given}, and one made now is another"
    )]
    OtherFile { given: B256 },
    #[error("no handover from this directory: a new directory has taken its file already")]
    Used,
    #[error("no start with this handover file: {0}")]
    Start(String),
    #[error(
        "vote floor {floor} is too low: with this handover file it has to be at least {least}, \
         the view after a timeout of view {view} ({what})"
    )]
    FloorTooLow {
        floor: u64,
        least: u64,
        view: u64,
        what: &'static str,
    },
}

pub(crate) fn sha256(bytes: &[u8]) -> B256 {
    B256::from_slice(&Sha256::digest(bytes))
}
