//! The parent and number of the blocks this node made as leader, kept with
//! the very bytes they were read from.
//!
//! The consensus loop reads a block's execution parent out of its broadcast,
//! which decodes the whole payload: hundreds of milliseconds for a full
//! block. For a block this node has just made, the task that encoded it had
//! both at hand. `N42_LEADER_OWN_LINK=1` (off by default) notes them here.
//!
//! A note answers only for the same allocation of the broadcast and the same
//! block hash, never for "the latest own block"; anything else is decoded as
//! without the switch.

use super::SharedBlockData;
use alloy_primitives::B256;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, OnceLock, PoisonError, Weak},
};

/// Notes kept; an older block's parent is decoded again.
const MAX_LINKS: usize = 64;

struct Link {
    /// Keeps the allocation's address from being given out again, not its
    /// bytes.
    data: Weak<Vec<u8>>,
    block_hash: B256,
    parent: B256,
    number: u64,
}

static LINKS: Mutex<VecDeque<Link>> = Mutex::new(VecDeque::new());

pub(super) const SWITCH: &str = "N42_LEADER_OWN_LINK";

pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var(SWITCH).is_ok_and(|v| v == "1"))
}

/// Why this node must not start with `N42_LEADER_OWN_LINK=1`, or `None` when
/// it may (or the switch is off): a bench-only switch, never on a Profile-1
/// genesis.
pub fn refusal(profile1_node: bool) -> Option<String> {
    refusal_from(profile1_node, |name| std::env::var(name).ok())
}

fn refusal_from(profile1_node: bool, var: impl Fn(&str) -> Option<String>) -> Option<String> {
    let on = |name: &str| var(name).as_deref() == Some("1");
    if !on(SWITCH) {
        return None;
    }
    if !on("N42_BENCH_UNSAFE") {
        return Some(format!(
            "{SWITCH} refused: a bench-only switch; set N42_BENCH_UNSAFE=1"
        ));
    }
    profile1_node.then(|| format!("{SWITCH} refused: the genesis is Profile 1"))
}

/// Notes the parent and number of the block `data` carries, as read from the
/// execution payload `data` was encoded from.
pub(super) fn note(data: &SharedBlockData, block_hash: B256, parent: B256, number: u64) {
    let mut links = LINKS.lock().unwrap_or_else(PoisonError::into_inner);
    while links.len() >= MAX_LINKS {
        links.pop_front();
    }
    links.push_back(Link {
        data: Arc::downgrade(data),
        block_hash,
        parent,
        number,
    });
}

/// What was noted of exactly this broadcast of exactly this block.
pub(super) fn of(data: &SharedBlockData, block_hash: &B256) -> Option<(B256, u64)> {
    LINKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .rev()
        .find(|link| {
            std::ptr::eq(link.data.as_ptr(), Arc::as_ptr(data)) && link.block_hash == *block_hash
        })
        .map(|link| (link.parent, link.number))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_answers_only_for_its_own_bytes_and_hash() {
        let [hash, parent, other] = [0xa1, 0xa2, 0xa3].map(B256::repeat_byte);
        let data: SharedBlockData = Arc::new(vec![1, 2, 3]);
        assert_eq!(of(&data, &hash), None);
        note(&data, hash, parent, 7);
        assert_eq!(of(&data, &hash), Some((parent, 7)));
        assert_eq!(of(&Arc::clone(&data), &hash), Some((parent, 7)));
        // Another hash, and equal bytes in another place.
        assert_eq!(of(&data, &other), None);
        assert_eq!(of(&Arc::new(data.as_ref().clone()), &hash), None);
        // The bytes go; no later broadcast can take their place.
        drop(data);
        for _ in 0..256 {
            let later: SharedBlockData = Arc::new(vec![1, 2, 3]);
            assert_eq!(of(&later, &hash), None);
        }
    }

    #[test]
    fn the_switch_is_refused_on_profile1_and_outside_the_bench() {
        let refusal = |profile1: bool, off: &str| {
            refusal_from(profile1, |name| (name != off).then(|| "1".to_owned()))
        };
        assert_eq!(refusal(false, ""), None);
        assert_eq!(refusal(true, SWITCH), None);
        assert!(refusal(true, "").is_some());
        assert!(refusal(false, "N42_BENCH_UNSAFE").is_some());
    }
}
