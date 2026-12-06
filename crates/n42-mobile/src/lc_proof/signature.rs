//! The signature-verification path of light client proof v1 (section 4 steps
//! 3, 5, 6 and 7). Everything that decides whether a CommitQC was signed by
//! a quorum of the pinned genesis set is in this file and the n42-primitives
//! functions it calls, so it can be reviewed on its own:
//!
//! - `n42_primitives::bls::BlsSignature::from_bytes_validated` (length 96,
//!   canonical compressed G2, not the identity, in the subgroup);
//! - `n42_primitives::consensus::h2_qc::{h2_signer_indices,
//!   verify_h2_v4_commit_qc, h2_v4_sync_anchor_verdict}` (canonical bitmap
//!   for exactly n keys, quorum, FastAggregateVerify);
//! - `n42_primitives::consensus` `h2_v4_commit_signing_message` (the 120-byte
//!   Commit preimage) and `AggregateSignature::verify_h2_v4_aggregate` (POP
//!   DST `BLS_SIG_BLS12381G2_XMD:SHA-256_SSWU_RO_POP_`).
//!
//! The pinned keys were validated (subgroup, not the identity) once in
//! [`LcProofPins::new`]; Rule A (zero `changes_hash`) is checked by the
//! caller before anything here runs, and the Commit message is always built
//! over a zero `changes_hash`.

use alloy_primitives::B256;
use n42_primitives::BlsSignature;
use n42_primitives::consensus::h2_qc::{
    H2QuorumCertificate, H2V4AnchorVerdict, H2V4QcError, h2_signer_indices,
    h2_v4_sync_anchor_verdict, verify_h2_v4_commit_qc,
};

use super::{FormatError, LcProofError, LcProofPins};

/// Step 3, the QC's signer bitmap: canonical for exactly the pinned n (count
/// field == n, `ceil(n/8)` bytes, zero padding), else `bitmap`; no bit set is
/// `quorum` (section 4 step 3). Returns the signer indices, ascending.
pub(super) fn decode_signers(
    qc: &H2QuorumCertificate,
    pins: &LcProofPins,
) -> Result<Vec<u32>, LcProofError> {
    let signers = h2_signer_indices(&qc.signers_bitmap, pins.validators.len()).ok_or(
        LcProofError::Bitmap {
            expected: pins.validators.len(),
        },
    )?;
    if signers.is_empty() {
        return Err(LcProofError::Quorum {
            actual: 0,
            required: pins.quorum,
        });
    }
    Ok(signers)
}

/// Step 3, the aggregate signature as a point: exactly 96 bytes, decompresses,
/// not the identity, in the G2 subgroup. Any other value is `format`.
pub(super) fn decode_aggregate(qc: &H2QuorumCertificate) -> Result<BlsSignature, LcProofError> {
    BlsSignature::from_bytes_validated(&qc.aggregate_signature)
        .map_err(|error| LcProofError::Format(FormatError::Signature(error)))
}

/// Steps 5 to 7: at least `q = n - f` signers, then FastAggregateVerify of
/// the signers' keys (index order) over the 120-byte Commit-domain preimage
/// `"N42H2V4" || 0x03 || chain_id || G || qc.view || qc.block_hash || 0^32`
/// with the POP DST. A quorum signature that verifies only over the 88-byte
/// Vote-domain preimage is a PrepareQC: `prepare_domain`, never accepted.
///
/// The caller has run [`decode_signers`] and [`decode_aggregate`] on the same
/// QC, so a bitmap or encoding fault cannot reach here.
pub(super) fn verify_commit_signature(
    qc: &H2QuorumCertificate,
    pins: &LcProofPins,
) -> Result<(), LcProofError> {
    match verify_h2_v4_commit_qc(
        qc,
        pins.identity(),
        B256::ZERO,
        &pins.validators,
        pins.quorum,
    ) {
        Ok(()) => Ok(()),
        Err(H2V4QcError::InvalidBitmap { expected }) => Err(LcProofError::Bitmap { expected }),
        Err(H2V4QcError::InsufficientQuorum { actual, required }) => {
            Err(LcProofError::Quorum { actual, required })
        }
        Err(H2V4QcError::InvalidSignature) => {
            // Not a Commit-domain quorum signature. Only to name the fault:
            // a Vote-domain quorum is refused as prepare_domain, anything
            // else as bad_signature. Neither is ever accepted.
            match h2_v4_sync_anchor_verdict(qc, pins.identity(), &pins.validators, pins.quorum) {
                H2V4AnchorVerdict::PrepareDomain => Err(LcProofError::PrepareDomain),
                H2V4AnchorVerdict::Verified | H2V4AnchorVerdict::Invalid => {
                    Err(LcProofError::BadSignature)
                }
            }
        }
    }
}
