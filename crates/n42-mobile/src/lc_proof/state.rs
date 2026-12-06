//! Light client proof v1 state entries (section 3 framing, section 4 step 9).

use alloy_primitives::{Address, B256, U256};
use n42_twig_core::TWIG_SIZE;
use n42_twig_core::qmdb_compat::{
    QmdbProof, decode_gov5_account_value, gov5_account_key, gov5_storage_key,
};

use super::{FinalHeader, FormatError, LcProofError, ProvenState, ProvenValue, Reader, StateError};

const KIND_ACCOUNT: u8 = 1;
const KIND_STORAGE: u8 = 2;

/// One framed entry, before verification.
pub(super) struct StateEntry<'a> {
    anchor: u16,
    address: [u8; 20],
    slot: Option<[u8; 32]>,
    proof: &'a [u8],
}

/// `state_count u16 || state_count x (anchor u16 || kind u8 || address 20 ||
/// [slot 32 if kind 2] || proof_len u32 || proof)`. Framing faults are
/// `format`; the proof bytes are only decoded in [`verify_entry`].
pub(super) fn decode_entries<'a>(r: &mut Reader<'a>) -> Result<Vec<StateEntry<'a>>, LcProofError> {
    let count = r.u16("state_count")?;
    let mut entries = Vec::with_capacity(usize::from(count).min(r.rest.len() / 27));
    for entry in 0..usize::from(count) {
        let anchor = r.u16("state anchor")?;
        let kind = r.take(1, "state kind")?[0];
        let address = r.array::<20>("state address")?;
        let slot = match kind {
            KIND_ACCOUNT => None,
            KIND_STORAGE => Some(r.array::<32>("state slot")?),
            kind => return Err(LcProofError::Format(FormatError::StateKind { entry, kind })),
        };
        let len = r.u32("state proof_len")? as usize;
        let proof = r.take(len, "state proof")?;
        entries.push(StateEntry {
            anchor,
            address,
            slot,
            proof,
        });
    }
    Ok(entries)
}

/// Step 9 for one entry: `anchor < header_count`; the QMDB v2 proof decodes
/// (codec 0x02, twig height 11), its leaf is active, and it verifies for
/// `Blake3(address)` or `Blake3(address || slot)` under
/// `headers[anchor].stateRoot`; the value is a canonical `MarshalV2` account
/// or a 32-byte slot.
pub(super) fn verify_entry(
    index: usize,
    entry: &StateEntry<'_>,
    headers: &[FinalHeader],
) -> Result<ProvenState, LcProofError> {
    let fail = |error| LcProofError::State {
        entry: index,
        error,
    };
    let header = &headers
        .get(usize::from(entry.anchor))
        .ok_or_else(|| {
            fail(StateError::AnchorOutOfRange {
                anchor: entry.anchor,
                headers: headers.len(),
            })
        })?
        .header
        .header;
    let proof = QmdbProof::decode(entry.proof).map_err(|error| fail(StateError::Decode(error)))?;
    let key = match &entry.slot {
        None => gov5_account_key(&entry.address),
        Some(slot) => gov5_storage_key(&entry.address, slot),
    };
    // verify_for_key checks the active bit too; this only names the fault.
    let local = (proof.slot % TWIG_SIZE as u64) as usize;
    if proof.active_bits[local / 8] & (1 << (local % 8)) == 0 {
        return Err(fail(StateError::InactiveLeaf));
    }
    if !proof.verify_for_key(&header.state_root.0, &key) {
        return Err(fail(StateError::NotProven));
    }
    let value = match entry.slot {
        None => {
            let account = decode_gov5_account_value(&proof.value)
                .map_err(|_| fail(StateError::AccountLeaf))?;
            // An all-empty leaf (`[0]`) is returned as Account { 0, 0,
            // None }; the node reads the same leaf as absent (EIP-161). It is
            // the same value: this API does not tell empty from absent.
            ProvenValue::Account {
                nonce: account.nonce,
                balance: U256::from_be_bytes(account.balance),
                code_hash: account.code_hash.map(B256::from),
            }
        }
        Some(slot) => {
            let value: [u8; 32] = proof
                .value
                .as_slice()
                .try_into()
                .map_err(|_| fail(StateError::StorageValueLength(proof.value.len())))?;
            ProvenValue::Storage {
                slot: B256::from(slot),
                value: B256::from(value),
            }
        }
    };
    Ok(ProvenState {
        anchor: entry.anchor,
        anchor_number: header.number,
        address: Address::from(entry.address),
        value,
        raw_value: proof.value,
    })
}
