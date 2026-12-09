//! The gov5 H2 quorum-certificate wire form and its H2-v4 verification core.
//!
//! These are the pure parts of the H2 codec (`n42-network::h2_wire`) and of the
//! H2-v4 finality checks (`n42-consensus-service::h2_finality`), kept here so a
//! light client (n42-mobile) can verify a CommitQC without the network and
//! consensus crates. Those crates re-export or wrap everything below; the
//! behaviour is the one they had.
//!
//! QC wire: `view u64 || len u32 || block_hash 32 || len u32 || aggregate ||
//! len u32 || bitmap`, little-endian, no trailing bytes. Bitmap: `count u16 ||
//! ceil(count/8) bytes`, validator `i` at bit `i % 8` of byte `2 + i/8`, the
//! padding bits zero. An empty bitmap field is the genesis QC's.

use std::borrow::Borrow;

use alloy_primitives::B256;

use super::h2_v4::{H2V4ChainIdentity, commit_signing_message, vote_signing_message};
use crate::bls::{AggregateSignature, BlsPublicKey, BlsSignature};

/// Largest aggregate-signature field a QC may carry.
pub const H2_QC_MAX_SIGNATURE: usize = 256;
/// Largest bitmap field a QC may carry.
pub const H2_QC_MAX_BITMAP: usize = 1024;
/// Largest validator count a bitmap may declare.
pub const H2_QC_MAX_VALIDATORS: usize = 4096;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct H2QuorumCertificate {
    pub view: u64,
    pub block_hash: B256,
    pub aggregate_signature: Vec<u8>,
    /// Exact gov5 representation: uint16 validator count followed by bits.
    pub signers_bitmap: Vec<u8>,
}

/// Why bytes are not a QC wire. `n42-network::h2_wire::H2WireError` has a
/// variant of the same name for each.
#[derive(Clone, Debug, thiserror::Error, Eq, PartialEq)]
pub enum H2QcWireError {
    #[error("H2 message is truncated")]
    Truncated,
    #[error("H2 message has trailing bytes")]
    TrailingBytes,
    #[error("H2 byte field is {actual} bytes; maximum is {max}")]
    FieldTooLarge { actual: usize, max: usize },
    #[error("H2 block hash must be 32 bytes, got {0}")]
    InvalidBlockHashLength(usize),
    #[error("invalid non-canonical H2 signer bitmap")]
    InvalidBitmap,
}

/// Decodes the canonical gov5 QC wire: strict lengths, a canonical bitmap
/// shape with zero padding, and no trailing bytes. The signature bytes are
/// not decompressed here.
pub fn decode_h2_qc(data: &[u8]) -> Result<H2QuorumCertificate, H2QcWireError> {
    let mut offset = 0;
    let view = read_u64(data, &mut offset)?;
    let hash = read_bytes_at(data, &mut offset, 32)?;
    if hash.len() != 32 {
        return Err(H2QcWireError::InvalidBlockHashLength(hash.len()));
    }
    let block_hash = B256::from_slice(hash);
    let aggregate_signature = read_bytes_at(data, &mut offset, H2_QC_MAX_SIGNATURE)?.to_vec();
    let signers_bitmap = read_bytes_at(data, &mut offset, H2_QC_MAX_BITMAP)?.to_vec();
    validate_h2_bitmap(&signers_bitmap)?;
    if offset != data.len() {
        return Err(H2QcWireError::TrailingBytes);
    }
    Ok(H2QuorumCertificate {
        view,
        block_hash,
        aggregate_signature,
        signers_bitmap,
    })
}

/// The bitmap shape rule of the wire: empty, or `count u16` with
/// `1 <= count <= 4096`, exactly `ceil(count/8)` bytes after it, and the
/// padding bits of the last byte zero. Whether `count` is the set's size is
/// the verifier's check ([`h2_signer_indices`]).
pub fn validate_h2_bitmap(bitmap: &[u8]) -> Result<(), H2QcWireError> {
    if bitmap.is_empty() {
        return Ok(());
    }
    if bitmap.len() < 2 {
        return Err(H2QcWireError::InvalidBitmap);
    }
    let count = u16::from_le_bytes([bitmap[0], bitmap[1]]) as usize;
    if count == 0 || count > H2_QC_MAX_VALIDATORS {
        return Err(H2QcWireError::InvalidBitmap);
    }
    let expected = 2 + count.div_ceil(8);
    if bitmap.len() != expected {
        return Err(H2QcWireError::InvalidBitmap);
    }
    if !count.is_multiple_of(8) {
        let used_mask = (1u8 << (count % 8)) - 1;
        if bitmap[expected - 1] & !used_mask != 0 {
            return Err(H2QcWireError::InvalidBitmap);
        }
    }
    Ok(())
}

/// The signer indices of a bitmap that is canonical for a set of exactly
/// `set_size` validators (count field == `set_size`, exact length, zero
/// padding), in ascending order. `None` for any other shape, including the
/// empty field.
pub fn h2_signer_indices(bitmap: &[u8], set_size: usize) -> Option<Vec<u32>> {
    let encoded_count = bitmap
        .get(..2)
        .and_then(|bytes| <[u8; 2]>::try_from(bytes).ok())
        .map(u16::from_le_bytes)
        .map(usize::from);
    let byte_count = set_size.div_ceil(8);
    if encoded_count != Some(set_size) || bitmap.len() != 2 + byte_count {
        return None;
    }
    if !set_size.is_multiple_of(8) {
        let used_mask = (1u16 << (set_size % 8)) as u8 - 1;
        if bitmap.last().is_some_and(|last| last & !used_mask != 0) {
            return None;
        }
    }
    Some(
        (0..set_size)
            .filter(|index| bitmap[2 + index / 8] & (1 << (index % 8)) != 0)
            .map(|index| index as u32)
            .collect(),
    )
}

/// Why a QC is not an H2-v4 CommitQC of a set.
#[derive(Clone, Debug, thiserror::Error, Eq, PartialEq)]
pub enum H2V4QcError {
    #[error("H2-v4 signer bitmap is not canonical for validator set size {expected}")]
    InvalidBitmap { expected: usize },
    #[error("H2-v4 CommitQC has {actual} signers; quorum requires {required}")]
    InsufficientQuorum { actual: usize, required: usize },
    #[error("H2-v4 CommitQC signature is invalid")]
    InvalidSignature,
}

/// The keys of a QC's signers, in index order, once the bitmap is canonical
/// for `keys` and carries at least `quorum` signers. `keys` is the set in
/// index order, owned (`&[BlsPublicKey]`) or borrowed (`&[&BlsPublicKey]`).
pub fn h2_v4_quorum_signers<'a, K: Borrow<BlsPublicKey>>(
    qc: &H2QuorumCertificate,
    keys: &'a [K],
    quorum: usize,
) -> Result<Vec<&'a BlsPublicKey>, H2V4QcError> {
    let indices =
        h2_signer_indices(&qc.signers_bitmap, keys.len()).ok_or(H2V4QcError::InvalidBitmap {
            expected: keys.len(),
        })?;
    if indices.len() < quorum {
        return Err(H2V4QcError::InsufficientQuorum {
            actual: indices.len(),
            required: quorum,
        });
    }
    // Canonical for keys.len(): every index is below it.
    Ok(indices
        .iter()
        .map(|&index| keys[index as usize].borrow())
        .collect())
}

/// The H2-v4 CommitQC check: a canonical bitmap for `keys`, at least `quorum`
/// signers, and an aggregate that verifies (FastAggregateVerify, POP DST,
/// signature group-checked) over the 120-byte Commit preimage of
/// `(qc.view, qc.block_hash, changes_hash)`.
///
/// `keys` MUST have passed [`BlsPublicKey::validate`]. Ruling A (a zero
/// `changes_hash`) and the view sentinels are the caller's, before this.
pub fn verify_h2_v4_commit_qc<K: Borrow<BlsPublicKey>>(
    qc: &H2QuorumCertificate,
    identity: H2V4ChainIdentity,
    changes_hash: B256,
    keys: &[K],
    quorum: usize,
) -> Result<(), H2V4QcError> {
    let signers = h2_v4_quorum_signers(qc, keys, quorum)?;
    let signature_bytes: [u8; 96] = qc
        .aggregate_signature
        .as_slice()
        .try_into()
        .map_err(|_| H2V4QcError::InvalidSignature)?;
    let signature =
        BlsSignature::from_bytes(&signature_bytes).map_err(|_| H2V4QcError::InvalidSignature)?;
    let message = commit_signing_message(identity, qc.view, qc.block_hash, changes_hash);
    AggregateSignature::verify_h2_v4_aggregate(&message, &signature, &signers)
        .map_err(|_| H2V4QcError::InvalidSignature)
}

/// Verdict of [`h2_v4_sync_anchor_verdict`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum H2V4AnchorVerdict {
    /// A commit-domain QC with a quorum of the given set: a sync anchor.
    Verified,
    /// A valid quorum, but in the vote/prepare domain: not an anchor.
    PrepareDomain,
    /// Wrong bitmap shape, too few signers, or a signature that verifies in
    /// no domain. A provable fault of whoever served it.
    Invalid,
}

/// The sync-anchor check over a set given as its keys and quorum size (the
/// core of `n42-consensus-service::h2_finality::verify_h2_v4_sync_anchor`):
/// `qc` is an anchor only when it names a view in `1..2^64-1` and a non-zero
/// block, carries at least `max(quorum, 2f+1)` signers (`f = (n-1)/3`), and
/// its aggregate verifies over the Commit message with a zero changes hash.
/// A quorum that verifies only over the 88-byte Vote message reports
/// [`H2V4AnchorVerdict::PrepareDomain`]. `keys` MUST be pre-validated.
pub fn h2_v4_sync_anchor_verdict<K: Borrow<BlsPublicKey>>(
    qc: &H2QuorumCertificate,
    identity: H2V4ChainIdentity,
    keys: &[K],
    quorum: usize,
) -> H2V4AnchorVerdict {
    // AM34: no certificate names view 2^64-1.
    if qc.view == 0 || qc.view == u64::MAX || qc.block_hash == B256::ZERO {
        return H2V4AnchorVerdict::Invalid;
    }
    let n = keys.len();
    let required = quorum.max(2 * (n.saturating_sub(1) / 3) + 1);
    let Ok(signers) = h2_v4_quorum_signers(qc, keys, required) else {
        return H2V4AnchorVerdict::Invalid;
    };
    let Ok(signature_bytes) = <[u8; 96]>::try_from(qc.aggregate_signature.as_slice()) else {
        return H2V4AnchorVerdict::Invalid;
    };
    let Ok(signature) = BlsSignature::from_bytes(&signature_bytes) else {
        return H2V4AnchorVerdict::Invalid;
    };
    let commit = commit_signing_message(identity, qc.view, qc.block_hash, B256::ZERO);
    if AggregateSignature::verify_h2_v4_aggregate(&commit, &signature, &signers).is_ok() {
        return H2V4AnchorVerdict::Verified;
    }
    let vote = vote_signing_message(identity, qc.view, qc.block_hash);
    if AggregateSignature::verify_h2_v4_aggregate(&vote, &signature, &signers).is_ok() {
        return H2V4AnchorVerdict::PrepareDomain;
    }
    H2V4AnchorVerdict::Invalid
}

fn read_u64(data: &[u8], offset: &mut usize) -> Result<u64, H2QcWireError> {
    let end = offset.checked_add(8).ok_or(H2QcWireError::Truncated)?;
    let bytes = data.get(*offset..end).ok_or(H2QcWireError::Truncated)?;
    *offset = end;
    Ok(u64::from_le_bytes(
        bytes.try_into().expect("length checked"),
    ))
}

/// `len u32 || bytes`, `len <= max`, at `offset`.
fn read_bytes_at<'a>(
    data: &'a [u8],
    offset: &mut usize,
    max: usize,
) -> Result<&'a [u8], H2QcWireError> {
    let rest = data.get(*offset..).ok_or(H2QcWireError::Truncated)?;
    if rest.len() < 4 {
        return Err(H2QcWireError::Truncated);
    }
    let len = u32::from_le_bytes(rest[..4].try_into().expect("length checked")) as usize;
    if len > max {
        return Err(H2QcWireError::FieldTooLarge { actual: len, max });
    }
    let end = 4usize.checked_add(len).ok_or(H2QcWireError::Truncated)?;
    let bytes = rest.get(4..end).ok_or(H2QcWireError::Truncated)?;
    *offset = offset.checked_add(end).ok_or(H2QcWireError::Truncated)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bls::BlsSecretKey;

    fn wire(view: u64, hash: &[u8], sig: &[u8], bitmap: &[u8]) -> Vec<u8> {
        let mut out = view.to_le_bytes().to_vec();
        for field in [hash, sig, bitmap] {
            out.extend_from_slice(&(field.len() as u32).to_le_bytes());
            out.extend_from_slice(field);
        }
        out
    }

    #[test]
    fn qc_wire_decode_is_strict() {
        let good = wire(7, &[3; 32], &[1; 96], &[5, 0, 0b0001_0111]);
        let qc = decode_h2_qc(&good).unwrap();
        assert_eq!(qc.view, 7);
        assert_eq!(qc.signers_bitmap, [5, 0, 0b0001_0111]);

        let mut trailing = good.clone();
        trailing.push(0);
        assert_eq!(decode_h2_qc(&trailing), Err(H2QcWireError::TrailingBytes));
        assert_eq!(
            decode_h2_qc(&good[..good.len() - 1]),
            Err(H2QcWireError::Truncated)
        );
        assert_eq!(
            decode_h2_qc(&wire(7, &[3; 31], &[1; 96], &[])),
            Err(H2QcWireError::InvalidBlockHashLength(31))
        );
        assert_eq!(
            decode_h2_qc(&wire(7, &[3; 32], &[1; 257], &[])),
            Err(H2QcWireError::FieldTooLarge {
                actual: 257,
                max: 256
            })
        );
        // A padding bit, a zero count, a short bitmap.
        for bitmap in [
            &[5u8, 0, 0b0010_0000][..],
            &[0, 0][..],
            &[5][..],
            &[9, 0, 1][..],
        ] {
            assert_eq!(
                decode_h2_qc(&wire(7, &[3; 32], &[1; 96], bitmap)),
                Err(H2QcWireError::InvalidBitmap),
                "{bitmap:?}"
            );
        }
    }

    #[test]
    fn signer_indices_require_the_exact_set_size() {
        assert_eq!(h2_signer_indices(&[4, 0, 0b1011], 4), Some(vec![0, 1, 3]));
        assert_eq!(h2_signer_indices(&[4, 0, 0], 4), Some(vec![]));
        // Count is not n, the empty field, a padding bit, a long bitmap.
        assert_eq!(h2_signer_indices(&[5, 0, 0b1011], 4), None);
        assert_eq!(h2_signer_indices(&[], 4), None);
        assert_eq!(h2_signer_indices(&[4, 0, 0b1_0000], 4), None);
        assert_eq!(h2_signer_indices(&[4, 0, 0b1011, 0], 4), None);
        assert_eq!(h2_signer_indices(&[8, 0, 0xff], 8), Some((0..8).collect()));
    }

    fn signed_qc(
        keys: &[BlsSecretKey],
        signers: &[usize],
        message: &[u8],
        view: u64,
        hash: B256,
    ) -> H2QuorumCertificate {
        let sigs: Vec<_> = signers
            .iter()
            .map(|&i| keys[i].sign_h2_v4(message))
            .collect();
        let refs: Vec<_> = sigs.iter().collect();
        let mut bitmap = vec![keys.len() as u8, 0];
        bitmap.resize(2 + keys.len().div_ceil(8), 0);
        for &i in signers {
            bitmap[2 + i / 8] |= 1 << (i % 8);
        }
        H2QuorumCertificate {
            view,
            block_hash: hash,
            aggregate_signature: AggregateSignature::aggregate(&refs)
                .unwrap()
                .to_bytes()
                .to_vec(),
            signers_bitmap: bitmap,
        }
    }

    #[test]
    fn commit_qc_core_tells_bitmap_quorum_signature_and_domain_apart() {
        let secrets: Vec<_> = (1..=4u8)
            .map(|i| BlsSecretKey::key_gen(&[i; 32]).unwrap())
            .collect();
        let keys: Vec<_> = secrets.iter().map(BlsSecretKey::public_key).collect();
        let identity = H2V4ChainIdentity {
            chain_id: 1143,
            genesis_hash: B256::repeat_byte(0x81),
        };
        let hash = B256::repeat_byte(0xaa);
        let commit = commit_signing_message(identity, 9, hash, B256::ZERO);
        let vote = vote_signing_message(identity, 9, hash);

        let good = signed_qc(&secrets, &[0, 1, 2], &commit, 9, hash);
        assert_eq!(
            verify_h2_v4_commit_qc(&good, identity, B256::ZERO, &keys, 3),
            Ok(())
        );
        assert_eq!(
            h2_v4_sync_anchor_verdict(&good, identity, &keys, 3),
            H2V4AnchorVerdict::Verified
        );

        let few = signed_qc(&secrets, &[0, 1], &commit, 9, hash);
        assert_eq!(
            verify_h2_v4_commit_qc(&few, identity, B256::ZERO, &keys, 3),
            Err(H2V4QcError::InsufficientQuorum {
                actual: 2,
                required: 3
            })
        );

        let mut wrong_count = good.clone();
        wrong_count.signers_bitmap[0] = 5;
        assert_eq!(
            verify_h2_v4_commit_qc(&wrong_count, identity, B256::ZERO, &keys, 3),
            Err(H2V4QcError::InvalidBitmap { expected: 4 })
        );

        let voted = signed_qc(&secrets, &[0, 1, 2], &vote, 9, hash);
        assert_eq!(
            verify_h2_v4_commit_qc(&voted, identity, B256::ZERO, &keys, 3),
            Err(H2V4QcError::InvalidSignature)
        );
        assert_eq!(
            h2_v4_sync_anchor_verdict(&voted, identity, &keys, 3),
            H2V4AnchorVerdict::PrepareDomain
        );

        let mut other_view = good.clone();
        other_view.view = 10;
        assert_eq!(
            h2_v4_sync_anchor_verdict(&other_view, identity, &keys, 3),
            H2V4AnchorVerdict::Invalid
        );
        for view in [0, u64::MAX] {
            let mut sentinel = good.clone();
            sentinel.view = view;
            assert_eq!(
                h2_v4_sync_anchor_verdict(&sentinel, identity, &keys, 3),
                H2V4AnchorVerdict::Invalid
            );
        }
    }
}
