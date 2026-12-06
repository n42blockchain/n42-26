//! The Prepare phase of phone receipt signing (spec section 5, n42-b2 API
//! ruling 2026-12-06): two phases, in spec order.
//!
//! - [`prepare_receipt`] (Prepare): section 4 on the proof (it must name
//!   header H+1), the parent link `header(H+1).parentHash == hash(H) ==
//!   packet.block_hash`, the transactions root recomputed from the packet's
//!   EIP-2718 bytes against `header(H).transactionsRoot`, and an early check
//!   against the signed-height record (floor and equivocation). It records
//!   nothing. It returns a [`PreparedReceipt`], whose transaction list is the
//!   only list the app may execute; the handle owns it and lends it out
//!   read-only.
//! - Finish: [`PreparedReceipt::check_receipts_root`] checks the computed
//!   receipts root against `header(H+1).receiptsRoot` and returns a
//!   [`ReceiptAuthorization`]. Writing the durable record (before the
//!   signature leaves the device) and signing are n42-mobile-ffi's (plan
//!   step 3), from that authorization only.
//!
//! Both types have private fields and no public constructor: a handle exists
//! only after [`verify_lc_proof_v1`] accepted the proof and every Prepare
//! check passed, and an authorization only from a handle. There is no
//! one-shot API, so nothing can execute before the finality check or on a
//! list other than the root-checked one.

use alloy_consensus::proofs::ordered_trie_root_with_encoder;
use alloy_primitives::{B256, keccak256};
use n42_chainspec::profile1::{Profile1Header, Profile1HeaderError};

use super::{FinalHeader, LcProofError, LcProofPins, verify_lc_proof_v1};

/// The floor of a signed-height record (mirrors n42-mobile-ffi's record).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SigningFloor {
    /// A fresh key: no height is below a floor.
    Unbounded,
    /// A key restored without its record whose floor is not set yet: sign
    /// nothing until it is.
    Pending,
    /// Sign only heights strictly above this one.
    At(u64),
}

/// What Prepare reads of the phone's durable signed-height record for
/// `(device key, chain_id, G)`. Prepare only reads it; Finish writes it.
pub trait SigningRecordView {
    fn signing_floor(&self) -> SigningFloor;
    /// The hash signed at `height`, if any.
    fn signed_hash_at(&self, height: u64) -> Option<B256>;
}

/// What the node's packet for block H carries, as the phone received it.
#[derive(Clone, Debug)]
pub struct ReceiptPacket {
    /// RLP of header H (24-element Profile-1).
    pub header_h_rlp: Vec<u8>,
    /// The packet's block hash; must be keccak256 of `header_h_rlp`.
    pub block_hash: B256,
    /// Block H's transactions, each its canonical EIP-2718 bytes, in order.
    pub transactions: Vec<Vec<u8>>,
}

/// Why Prepare or Finish refuses: the phone signs nothing.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PrepareError {
    #[error("no pins: the app build must supply chain_id, G and the genesis set")]
    NoPins,
    #[error("no signed-height record for this key and chain")]
    NoRecord,
    #[error("finality proof refused: {0}")]
    Proof(LcProofError),
    #[error("header H is not a Profile-1 header: {0}")]
    HeaderH(Profile1HeaderError),
    #[error("packet block_hash {packet} is not keccak256(RLP(header H)) {computed}")]
    PacketHash { packet: B256, computed: B256 },
    #[error("the proof's target is block {target}, not H+1 = {expected:?}")]
    TargetNotChild { target: u64, expected: Option<u64> },
    #[error("header(H+1).parentHash is not hash(H)")]
    ParentLink,
    #[error("transaction {index} is {len} bytes; no EIP-2718 transaction is shorter than 2")]
    ShortTransaction { index: usize, len: usize },
    #[error("transactions root {computed} is not header(H).transactionsRoot {header}")]
    TransactionsRoot { computed: B256, header: B256 },
    #[error("the record's floor is not set yet (restored key)")]
    FloorPending,
    #[error("height {height} is at or below the signed floor {floor}")]
    BelowFloor { height: u64, floor: u64 },
    #[error("another hash {signed} was signed at height {height}")]
    Equivocation { height: u64, signed: B256 },
    #[error("computed receipts root {computed} is not header(H+1).receiptsRoot {header}")]
    ReceiptsRoot { computed: B256, header: B256 },
}

/// The Prepare handle for block H. Built only by [`prepare_receipt`]; its
/// fields are private, so no other code can make one:
///
/// ```compile_fail
/// // The list is reachable only through the read-only accessor.
/// fn take(p: n42_mobile::PreparedReceipt) -> Vec<Vec<u8>> {
///     p.transactions
/// }
/// ```
#[derive(Debug)]
pub struct PreparedReceipt {
    block_hash: B256,
    number: u64,
    header_h: Profile1Header,
    /// Header H+1, final under the pins.
    child: FinalHeader,
    transactions: Vec<Vec<u8>>,
}

impl PreparedReceipt {
    /// The only transaction list the app may execute for block H: the one
    /// whose root equals `header(H).transactionsRoot`.
    pub fn transactions(&self) -> &[Vec<u8>] {
        &self.transactions
    }

    /// `hash(H)` = keccak256 of header H's RLP.
    pub const fn block_hash(&self) -> B256 {
        self.block_hash
    }

    /// The receipt number, taken from header H.
    pub const fn number(&self) -> u64 {
        self.number
    }

    /// Header H (the execution context).
    pub const fn header(&self) -> &Profile1Header {
        &self.header_h
    }

    /// Finish, first part: the computed receipts root of executing
    /// [`Self::transactions`] must equal `header(H+1).receiptsRoot`
    /// (deferred execution at depth 1). Consumes the handle.
    pub fn check_receipts_root(
        self,
        computed_receipts_root: B256,
    ) -> Result<ReceiptAuthorization, PrepareError> {
        let header = self.child.header.header.receipts_root;
        if computed_receipts_root != header {
            return Err(PrepareError::ReceiptsRoot {
                computed: computed_receipts_root,
                header,
            });
        }
        Ok(ReceiptAuthorization {
            block_hash: self.block_hash,
            number: self.number,
            receipts_root: header,
        })
    }
}

/// What the phone may record and then sign: `(hash, number, receiptsRoot)`
/// of a block whose child is final and whose results it reproduced. Built
/// only by [`PreparedReceipt::check_receipts_root`]:
///
/// ```compile_fail
/// fn forge(a: &mut n42_mobile::ReceiptAuthorization) {
///     a.number = 1;
/// }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReceiptAuthorization {
    block_hash: B256,
    number: u64,
    receipts_root: B256,
}

impl ReceiptAuthorization {
    pub const fn block_hash(&self) -> B256 {
        self.block_hash
    }

    pub const fn number(&self) -> u64 {
        self.number
    }

    pub const fn receipts_root(&self) -> B256 {
        self.receipts_root
    }

    /// The 72-byte receipt message `hash || number u64 LE || receiptsRoot`.
    pub fn signing_message(&self) -> Vec<u8> {
        crate::receipt::build_signing_message(&self.block_hash, self.number, &self.receipts_root)
    }
}

/// The transactions root of EIP-2718 bytes: the ordered trie keyed by
/// `rlp(index)`, each value the bytes as given (alloy's
/// `calculate_transaction_root` without re-encoding).
///
/// Elements of 0 or 1 byte are refused before hashing: no EIP-2718
/// transaction is that short (a typed one is a type byte plus a payload, a
/// legacy one an RLP list of nine items), and an empty element is where
/// trie implementations disagree (alloy writes a leaf with an empty value;
/// a geth-style trie treats an empty value as a deletion).
pub fn transactions_root_2718(transactions: &[Vec<u8>]) -> Result<B256, PrepareError> {
    if let Some((index, tx)) = transactions.iter().enumerate().find(|(_, tx)| tx.len() < 2) {
        return Err(PrepareError::ShortTransaction {
            index,
            len: tx.len(),
        });
    }
    Ok(ordered_trie_root_with_encoder(transactions, |tx, buf| {
        buf.extend_from_slice(tx)
    }))
}

/// Prepare (section 5 rules 1, 2 up to execution, and 3 as an early check).
/// Records nothing. See the module doc.
pub fn prepare_receipt(
    proof: &[u8],
    packet: ReceiptPacket,
    pins: Option<&LcProofPins>,
    record: Option<&dyn SigningRecordView>,
) -> Result<PreparedReceipt, PrepareError> {
    let pins = pins.ok_or(PrepareError::NoPins)?;
    let record = record.ok_or(PrepareError::NoRecord)?;

    // Rule 1: finality of H+1, then the parent link; the number is header H's.
    let verified = verify_lc_proof_v1(proof, pins).map_err(PrepareError::Proof)?;
    let header_h = Profile1Header::decode(&packet.header_h_rlp).map_err(PrepareError::HeaderH)?;
    let block_hash = keccak256(&packet.header_h_rlp);
    if packet.block_hash != block_hash {
        return Err(PrepareError::PacketHash {
            packet: packet.block_hash,
            computed: block_hash,
        });
    }
    let number = header_h.header.number;
    let child = verified.target;
    let expected = number.checked_add(1);
    if Some(child.header.header.number) != expected {
        return Err(PrepareError::TargetNotChild {
            target: child.header.header.number,
            expected,
        });
    }
    if child.header.header.parent_hash != block_hash {
        return Err(PrepareError::ParentLink);
    }

    // Rule 2, before execution: bind the list to the final header H.
    let computed = transactions_root_2718(&packet.transactions)?;
    if computed != header_h.header.transactions_root {
        return Err(PrepareError::TransactionsRoot {
            computed,
            header: header_h.header.transactions_root,
        });
    }

    // Rule 3, early. This is not the authoritative check: in step 3 the
    // durable record API (keyed by device key, chain_id and G) must take the
    // ReceiptAuthorization and do the floor and equivocation check
    // atomically with the fsync, before the signature is made.
    match record.signing_floor() {
        SigningFloor::Pending => return Err(PrepareError::FloorPending),
        SigningFloor::At(floor) if number <= floor => {
            return Err(PrepareError::BelowFloor {
                height: number,
                floor,
            });
        }
        SigningFloor::At(_) | SigningFloor::Unbounded => {}
    }
    if let Some(signed) = record.signed_hash_at(number)
        && signed != block_hash
    {
        return Err(PrepareError::Equivocation {
            height: number,
            signed,
        });
    }

    Ok(PreparedReceipt {
        block_hash,
        number,
        header_h,
        child,
        transactions: packet.transactions,
    })
}
