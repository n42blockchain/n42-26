//! Signatures found good a short while ago (H2-v4 ciphersuite).
//!
//! A consensus message is checked by the network's workers before it is
//! passed on, and the engine asks for the same signatures again when it
//! counts the message; one certificate arrives inside many messages. The
//! second check of the same keys, message and signature bytes is a lookup.
//!
//! Only good ones are kept, under a hash of everything the check depends on,
//! so a lookup can never say more than the check said, and a flood of false
//! signatures changes nothing here.

use alloy_primitives::{B256, Keccak256};
use n42_primitives::bls::{BlsPublicKey, BlsSignature};
use std::collections::{HashSet, VecDeque};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

/// Signatures remembered: two views of 500 members.
const KEPT: usize = 2048;

#[derive(Default)]
struct Store {
    known: HashSet<B256>,
    order: VecDeque<B256>,
}

static STORE: LazyLock<Mutex<Store>> = LazyLock::new(Mutex::default);

fn store() -> MutexGuard<'static, Store> {
    STORE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn id(keys: &[&BlsPublicKey], message: &[u8], signature: &BlsSignature) -> B256 {
    let mut hasher = Keccak256::new();
    hasher.update((keys.len() as u64).to_le_bytes());
    for key in keys {
        hasher.update(key.to_bytes());
    }
    hasher.update(signature.to_bytes());
    hasher.update(message);
    hasher.finalize()
}

/// Whether `signature` of `keys` over `message` was found good.
pub(super) fn known(keys: &[&BlsPublicKey], message: &[u8], signature: &BlsSignature) -> bool {
    let id = id(keys, message, signature);
    store().known.contains(&id)
}

pub(super) fn remember(keys: &[&BlsPublicKey], message: &[u8], signature: &BlsSignature) {
    let id = id(keys, message, signature);
    let mut store = store();
    if !store.known.insert(id) {
        return;
    }
    store.order.push_back(id);
    if store.order.len() > KEPT
        && let Some(oldest) = store.order.pop_front()
    {
        store.known.remove(&oldest);
    }
}

/// `check` unless the answer is known to be yes.
pub fn check_once(
    keys: &[&BlsPublicKey],
    message: &[u8],
    signature: &BlsSignature,
    check: impl FnOnce() -> bool,
) -> bool {
    if known(keys, message, signature) {
        return true;
    }
    let good = check();
    if good {
        remember(keys, message, signature);
    }
    good
}

#[cfg(test)]
mod tests {
    use super::*;
    use n42_primitives::BlsSecretKey;

    /// Known only for the very same keys, message and signature, and never
    /// after a check that failed.
    #[test]
    fn a_good_signature_is_checked_once_and_a_false_one_each_time() {
        let keys: Vec<_> = [41u8, 42]
            .iter()
            .map(|seed| BlsSecretKey::key_gen(&[*seed; 32]).unwrap())
            .collect();
        let (one, other) = (keys[0].public_key(), keys[1].public_key());
        let signature = keys[0].sign_h2_v4(b"store");
        let mut checks = 0;
        for _ in 0..3 {
            assert!(check_once(&[&one], b"store", &signature, || {
                checks += 1;
                true
            }));
        }
        assert_eq!(checks, 1);
        assert!(!known(&[&other], b"store", &signature));
        assert!(!known(&[&one, &other], b"store", &signature));
        assert!(!known(&[&one], b"stor", &signature));
        assert!(!known(&[&one], b"store", &keys[1].sign_h2_v4(b"store")));
        for _ in 0..3 {
            assert!(!check_once(&[&other], b"store", &signature, || {
                checks += 1;
                false
            }));
        }
        assert_eq!(checks, 4);
    }

    #[test]
    fn the_store_is_bounded() {
        let key = BlsSecretKey::key_gen(&[43; 32]).unwrap();
        let (public, signature) = (key.public_key(), key.sign_h2_v4(b"bound"));
        for n in 0..(KEPT as u64 + 100) {
            remember(&[&public], &n.to_le_bytes(), &signature);
        }
        let store = store();
        assert!(store.known.len() <= KEPT);
        assert_eq!(store.known.len(), store.order.len());
    }
}
