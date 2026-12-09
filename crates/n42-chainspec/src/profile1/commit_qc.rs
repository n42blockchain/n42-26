//! The `commit_qc/1` payload (N42 sync standard section 5.2) and the strict
//! Profile-1 header-chain check a light client runs on it.
//!
//! The payload codec moved here from `n42-network::sync_v11`, which
//! re-exports it unchanged; the network's own reply check still accepts both
//! header layouts. [`check_profile1_commit_qc_chain`] is Profile-1 only: every
//! header must decode with [`Profile1Header::decode`], with no fallback to the
//! gov5 native layout (light client proof v1, section 4 step 4).

use std::io;

use alloy_primitives::{B256, keccak256};
use n42_primitives::consensus::h2_qc::H2QuorumCertificate;

use super::header::{Profile1ExtraError, Profile1Header, Profile1HeaderError};

/// One header (HEADERS_ONLY, commit_qc) is at most 64 KiB (§6.1).
pub const MAX_SYNC_HEADER_BYTES: usize = 64 << 10;
/// A QC wire is at most 2048 bytes (§6.1).
pub const MAX_QC_WIRE_BYTES: usize = 2048;
/// At most 256 headers in one commit_qc reply (§5.2).
pub const MAX_COMMIT_QC_HEADERS: usize = 256;

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// `qc_len u32 || QC wire || header_count u16 || header_count x (u32 len || RLP header)`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommitQcPayload {
    pub qc_wire: Vec<u8>,
    /// From the QC's block downwards.
    pub headers: Vec<Vec<u8>>,
}

impl CommitQcPayload {
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        if self.qc_wire.len() > MAX_QC_WIRE_BYTES
            || self.headers.len() > MAX_COMMIT_QC_HEADERS
            || self
                .headers
                .iter()
                .any(|header| header.len() > MAX_SYNC_HEADER_BYTES)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "commit_qc payload exceeds its bounds",
            ));
        }
        let mut out = Vec::with_capacity(
            6 + self.qc_wire.len() + self.headers.iter().map(|h| 4 + h.len()).sum::<usize>(),
        );
        out.extend_from_slice(&(self.qc_wire.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.qc_wire);
        out.extend_from_slice(&(self.headers.len() as u16).to_le_bytes());
        for header in &self.headers {
            out.extend_from_slice(&(header.len() as u32).to_le_bytes());
            out.extend_from_slice(header);
        }
        Ok(out)
    }

    pub fn decode(encoded: &[u8]) -> io::Result<Self> {
        Self::decode_bounded(encoded, MAX_COMMIT_QC_HEADERS)
    }

    /// [`Self::decode`] with another bound on the header count. A CP1
    /// bundle (n42-rs `docs/CP1_CHECKPOINT_START.md` section 2) carries the
    /// same payload from the QC's block down to `max(P-255, 1)`, so a QC on
    /// `P+k` comes with up to `k+256` headers; the network limit stays
    /// [`MAX_COMMIT_QC_HEADERS`].
    pub fn decode_bounded(encoded: &[u8], max_headers: usize) -> io::Result<Self> {
        let (payload, consumed) = Self::decode_prefix(encoded, max_headers)?;
        if consumed != encoded.len() {
            return Err(invalid_data("commit_qc payload has trailing bytes"));
        }
        Ok(payload)
    }

    /// Decodes one payload at the front of `encoded` and returns it with the
    /// number of bytes it took; what follows is the caller's (a light-client
    /// proof carries its state entries after the payload). Same bounds as
    /// [`Self::decode_bounded`].
    pub fn decode_prefix(encoded: &[u8], max_headers: usize) -> io::Result<(Self, usize)> {
        let mut cursor = encoded;
        let mut take = |len: usize| -> io::Result<&[u8]> {
            if cursor.len() < len {
                return Err(invalid_data("commit_qc payload is truncated"));
            }
            let (head, rest) = cursor.split_at(len);
            cursor = rest;
            Ok(head)
        };
        let qc_len = u32::from_le_bytes(take(4)?.try_into().expect("four bytes")) as usize;
        if qc_len > MAX_QC_WIRE_BYTES {
            return Err(invalid_data("commit_qc QC exceeds 2048 bytes"));
        }
        let qc_wire = take(qc_len)?.to_vec();
        let count = u16::from_le_bytes(take(2)?.try_into().expect("two bytes")) as usize;
        if count > max_headers {
            return Err(invalid_data(format!(
                "commit_qc carries {count} headers, more than {max_headers}"
            )));
        }
        let mut headers = Vec::with_capacity(count);
        for _ in 0..count {
            let len = u32::from_le_bytes(take(4)?.try_into().expect("four bytes")) as usize;
            if len > MAX_SYNC_HEADER_BYTES {
                return Err(invalid_data("commit_qc header exceeds 64 KiB"));
            }
            headers.push(take(len)?.to_vec());
        }
        let consumed = encoded.len() - cursor.len();
        Ok((Self { qc_wire, headers }, consumed))
    }
}

/// Why a QC and its headers are not a Profile-1 final chain.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Profile1ChainError {
    /// The QC names view 0 (the genesis sentinel) or view 2^64-1 (AM34).
    #[error("QC view {0} is a sentinel (0 or 2^64-1)")]
    QcViewSentinel(u64),
    #[error("QC names the zero block hash")]
    ZeroBlockHash,
    #[error("no headers: a bare QC proves no header")]
    NoHeaders,
    #[error("header {index} is not a Profile-1 header: {error}")]
    Header {
        index: usize,
        error: Profile1HeaderError,
    },
    #[error("keccak256 of header 0 is not the QC's block hash")]
    QcBlock,
    #[error("header {}'s parentHash is not keccak256 of header {index}", index - 1)]
    ParentLink { index: usize },
    #[error("header {index}'s number is not one below header {}'s", index - 1)]
    NumberGap { index: usize },
    #[error("header 0's extraData has no Profile-1 view: {0}")]
    Extra(Profile1ExtraError),
    #[error("header 0 is from view {header_view}, above the QC's view {qc_view}")]
    ViewAboveQc { header_view: u64, qc_view: u64 },
}

impl Profile1ChainError {
    /// A decode or sentinel fault (light client proof v1 tag `format`),
    /// as opposed to a chain-link fault (tag `link`).
    pub const fn is_format(&self) -> bool {
        matches!(
            self,
            Self::QcViewSentinel(_) | Self::ZeroBlockHash | Self::NoHeaders | Self::Header { .. }
        )
    }
}

/// Light client proof v1, section 4 steps 3 (QC sentinels) and 4 (the chain),
/// over strictly decoded Profile-1 headers:
///
/// - `1 <= qc.view < 2^64-1` and `qc.block_hash != 0`;
/// - at least one header, each a 24-element Profile-1 header (no other
///   layout), hashed as keccak256 of its bytes as given;
/// - `keccak256(headers[0]) == qc.block_hash`, then for every `i > 0`
///   `headers[i].number + 1 == headers[i-1].number` and
///   `headers[i-1].parentHash == keccak256(headers[i])`;
/// - the view in `headers[0]`'s extraData is `<= qc.view` (a re-proposed
///   block keeps its header, so equality is not required).
///
/// The QC's signature is not checked here. Returns `(hash, header)` from the
/// QC's block down to the last (the target).
pub fn check_profile1_commit_qc_chain(
    qc: &H2QuorumCertificate,
    headers: &[Vec<u8>],
) -> Result<Vec<(B256, Profile1Header)>, Profile1ChainError> {
    if qc.view == 0 || qc.view == u64::MAX {
        return Err(Profile1ChainError::QcViewSentinel(qc.view));
    }
    if qc.block_hash == B256::ZERO {
        return Err(Profile1ChainError::ZeroBlockHash);
    }
    if headers.is_empty() {
        return Err(Profile1ChainError::NoHeaders);
    }
    let mut chain: Vec<(B256, Profile1Header)> = Vec::with_capacity(headers.len());
    for (index, raw) in headers.iter().enumerate() {
        let header = Profile1Header::decode(raw)
            .map_err(|error| Profile1ChainError::Header { index, error })?;
        chain.push((keccak256(raw), header));
    }
    if chain[0].0 != qc.block_hash {
        return Err(Profile1ChainError::QcBlock);
    }
    for index in 1..chain.len() {
        let child = &chain[index - 1].1.header;
        let (hash, header) = (&chain[index].0, &chain[index].1.header);
        if child.parent_hash != *hash {
            return Err(Profile1ChainError::ParentLink { index });
        }
        if header.number.checked_add(1) != Some(child.number) {
            return Err(Profile1ChainError::NumberGap { index });
        }
    }
    let header_view = chain[0].1.extra().map_err(Profile1ChainError::Extra)?.view;
    if header_view > qc.view {
        return Err(Profile1ChainError::ViewAboveQc {
            header_view,
            qc_view: qc.view,
        });
    }
    Ok(chain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile1::header::profile1_extra;
    use alloy_consensus::Header;

    fn header(number: u64, parent: B256, view: u64) -> Vec<u8> {
        Profile1Header {
            header: Header {
                number,
                parent_hash: parent,
                extra_data: profile1_extra(view, &[]),
                ..Default::default()
            },
            mobile_registry_root: B256::ZERO,
        }
        .encode()
    }

    /// Headers 12, 11, 10 (the QC's block first) and a QC on 12 at `view`.
    fn chain(view: u64, header_view: u64) -> (H2QuorumCertificate, Vec<Vec<u8>>) {
        let h10 = header(10, B256::repeat_byte(1), 1);
        let h11 = header(11, keccak256(&h10), 2);
        let h12 = header(12, keccak256(&h11), header_view);
        let qc = H2QuorumCertificate {
            view,
            block_hash: keccak256(&h12),
            aggregate_signature: vec![],
            signers_bitmap: vec![],
        };
        (qc, vec![h12, h11, h10])
    }

    #[test]
    fn payload_prefix_decode_reports_consumed_bytes() {
        let (_, headers) = chain(5, 5);
        let payload = CommitQcPayload {
            qc_wire: vec![7; 10],
            headers,
        };
        let mut bytes = payload.encode().unwrap();
        let len = bytes.len();
        bytes.extend_from_slice(&[0xee; 3]);
        assert_eq!(
            CommitQcPayload::decode_prefix(&bytes, MAX_COMMIT_QC_HEADERS).unwrap(),
            (payload.clone(), len)
        );
        assert!(CommitQcPayload::decode(&bytes).is_err());
        assert_eq!(CommitQcPayload::decode(&bytes[..len]).unwrap(), payload);
        assert!(CommitQcPayload::decode_prefix(&bytes[..len - 1], 256).is_err());
        assert!(CommitQcPayload::decode_prefix(&bytes, 2).is_err());
    }

    #[test]
    fn strict_chain_accepts_a_linked_chain_and_a_lower_header_view() {
        let (qc, headers) = chain(5, 5);
        let got = check_profile1_commit_qc_chain(&qc, &headers).unwrap();
        assert_eq!(
            got.iter().map(|(_, h)| h.header.number).collect::<Vec<_>>(),
            [12, 11, 10]
        );
        // A re-proposed block: its header view is below the QC's.
        let (qc, headers) = chain(9, 5);
        assert!(check_profile1_commit_qc_chain(&qc, &headers).is_ok());
    }

    #[test]
    fn strict_chain_refusals() {
        let (qc, headers) = chain(5, 5);
        let check = |qc: &H2QuorumCertificate, headers: &[Vec<u8>]| {
            check_profile1_commit_qc_chain(qc, headers).unwrap_err()
        };
        for view in [0, u64::MAX] {
            let mut bad = qc.clone();
            bad.view = view;
            assert_eq!(
                check(&bad, &headers),
                Profile1ChainError::QcViewSentinel(view)
            );
        }
        let mut bad = qc.clone();
        bad.block_hash = B256::ZERO;
        assert_eq!(check(&bad, &headers), Profile1ChainError::ZeroBlockHash);
        assert_eq!(check(&qc, &[]), Profile1ChainError::NoHeaders);

        // A trailing byte after header 1.
        let mut bad = headers.clone();
        bad[1].push(0);
        assert!(matches!(
            check(&qc, &bad),
            Profile1ChainError::Header { index: 1, .. }
        ));
        assert!(check(&qc, &bad).is_format());

        // The QC names another block.
        assert_eq!(check(&qc, &headers[1..]), Profile1ChainError::QcBlock);

        // A gap: 12 then 10, the parent link intact.
        let h12 = header(12, keccak256(&headers[2]), 5);
        let gap = vec![h12, headers[2].clone()];
        let mut gqc = qc.clone();
        gqc.block_hash = keccak256(&gap[0]);
        assert_eq!(
            check(&gqc, &gap),
            Profile1ChainError::NumberGap { index: 1 }
        );

        // Right numbers, wrong parent.
        let h11_other = header(11, B256::repeat_byte(9), 3);
        let bad = vec![headers[0].clone(), h11_other];
        assert_eq!(
            check(&qc, &bad),
            Profile1ChainError::ParentLink { index: 1 }
        );
        assert!(!check(&qc, &bad).is_format());

        // Header view above the QC view.
        let (qc, headers) = chain(5, 6);
        assert_eq!(
            check(&qc, &headers),
            Profile1ChainError::ViewAboveQc {
                header_view: 6,
                qc_view: 5
            }
        );

        // Header 0 without the N42H extra layout.
        let h = Profile1Header {
            header: Header {
                number: 1,
                extra_data: vec![0u8; 200].into(),
                ..Default::default()
            },
            mobile_registry_root: B256::ZERO,
        }
        .encode();
        let qc = H2QuorumCertificate {
            view: 5,
            block_hash: keccak256(&h),
            aggregate_signature: vec![],
            signers_bitmap: vec![],
        };
        assert_eq!(
            check(&qc, &[h]),
            Profile1ChainError::Extra(Profile1ExtraError::Magic)
        );
    }

    #[test]
    fn number_overflow_is_a_gap_not_a_panic() {
        let below = header(u64::MAX, B256::repeat_byte(2), 1);
        let top_linked = header(0, keccak256(&below), 1);
        let qc = H2QuorumCertificate {
            view: 5,
            block_hash: keccak256(&top_linked),
            aggregate_signature: vec![],
            signers_bitmap: vec![],
        };
        assert_eq!(
            check_profile1_commit_qc_chain(&qc, &[top_linked, below]).unwrap_err(),
            Profile1ChainError::NumberGap { index: 1 }
        );
    }
}
