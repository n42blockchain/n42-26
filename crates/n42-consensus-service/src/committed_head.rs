//! The consensus-committed head, shared with the JSON-RPC layer.
//!
//! The execution layer's canonical head can run ahead of what consensus has
//! committed: a leader that builds on a certified but uncommitted LockedQC
//! block makes that block reth's head through the build's forkchoice update.
//! JSON-RPC's `latest` must never name such a block. The orchestrator
//! publishes here, and only here, the block whose commit it has finalized on
//! the execution layer (`advance_execution_validated_head`); the RPC layer
//! resolves `latest` from it (`n42_node::committed_rpc`).

use alloy_primitives::B256;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

/// A block whose commit was finalized on the execution layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommittedHead {
    /// The block's hash.
    pub hash: B256,
    /// The view it was committed in (0 for a head taken over at start-up).
    pub view: u64,
}

/// What the orchestrator has said about the committed head.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HeadState {
    /// Start-up has not decided yet: JSON-RPC refuses `latest`, since the
    /// execution layer's head may be a persisted block never committed.
    #[default]
    Undecided,
    /// Start-up found no committed head to serve: requests pass through to
    /// the execution layer until the first commit.
    PassThrough,
    /// The committed head.
    Committed(CommittedHead),
}

/// How many earlier committed heads a handle remembers.
const EARLIER_HEADS: usize = 64;

/// A cloneable handle to the committed head: one writer (the orchestrator),
/// any number of readers.
#[derive(Clone, Debug)]
pub struct CommittedHeadHandle {
    sender: Arc<watch::Sender<HeadState>>,
    /// The heads published before the current one, newest first. A head is
    /// published ahead of the forkchoice update that makes it canonical; until
    /// then the newest canonical one of these is what `latest` names.
    earlier: Arc<Mutex<VecDeque<CommittedHead>>>,
}

impl Default for CommittedHeadHandle {
    fn default() -> Self {
        Self {
            sender: Arc::new(watch::Sender::new(HeadState::Undecided)),
            earlier: Arc::default(),
        }
    }
}

impl CommittedHeadHandle {
    /// Publishes `head`; readers are woken only when it changes.
    pub fn publish(&self, head: CommittedHead) {
        self.sender.send_if_modified(|current| {
            if *current == HeadState::Committed(head) {
                return false;
            }
            if let HeadState::Committed(former) = *current {
                let mut earlier = self.lock_earlier();
                earlier.push_front(former);
                earlier.truncate(EARLIER_HEADS);
            }
            *current = HeadState::Committed(head);
            true
        });
    }

    /// Start-up's explicit decision that there is no committed head to
    /// serve yet. Ignored once a head was published.
    pub fn pass_through(&self) {
        self.sender.send_if_modified(|current| {
            if *current != HeadState::Undecided {
                return false;
            }
            *current = HeadState::PassThrough;
            true
        });
    }

    fn lock_earlier(&self) -> std::sync::MutexGuard<'_, VecDeque<CommittedHead>> {
        self.earlier
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// The heads published before the current one, newest first.
    pub fn earlier(&self) -> Vec<CommittedHead> {
        self.lock_earlier().iter().copied().collect()
    }

    /// The current state.
    pub fn state(&self) -> HeadState {
        *self.sender.borrow()
    }

    /// Whether start-up has published a head or decided to pass through.
    pub fn is_decided(&self) -> bool {
        self.state() != HeadState::Undecided
    }

    /// The committed head, once one was published.
    pub fn current(&self) -> Option<CommittedHead> {
        match self.state() {
            HeadState::Committed(head) => Some(head),
            _ => None,
        }
    }

    /// A receiver woken on every change.
    pub fn subscribe(&self) -> watch::Receiver<HeadState> {
        self.sender.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn readers_see_each_change_once() {
        let handle = CommittedHeadHandle::default();
        assert_eq!(handle.current(), None);
        let mut rx = handle.subscribe();
        let head = CommittedHead {
            hash: B256::repeat_byte(1),
            view: 3,
        };
        assert!(!handle.is_decided());
        handle.publish(head);
        rx.changed().await.unwrap();
        assert_eq!(*rx.borrow_and_update(), HeadState::Committed(head));
        handle.publish(head);
        assert!(
            !rx.has_changed().unwrap(),
            "republishing the same head wakes nobody"
        );
        assert_eq!(handle.current(), Some(head));
        handle.pass_through();
        assert_eq!(
            handle.state(),
            HeadState::Committed(head),
            "a published head is never replaced by pass-through"
        );
    }

    #[test]
    fn pass_through_is_an_explicit_decision() {
        let handle = CommittedHeadHandle::default();
        assert_eq!(handle.state(), HeadState::Undecided);
        handle.pass_through();
        assert!(handle.is_decided());
        assert_eq!(handle.state(), HeadState::PassThrough);
        assert_eq!(handle.current(), None);
        let head = CommittedHead {
            hash: B256::repeat_byte(2),
            view: 4,
        };
        handle.publish(head);
        assert_eq!(handle.current(), Some(head), "the first commit ends pass-through");
    }
}
