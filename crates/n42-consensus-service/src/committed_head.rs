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
use std::sync::Arc;
use tokio::sync::watch;

/// A block whose commit was finalized on the execution layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommittedHead {
    /// The block's hash.
    pub hash: B256,
    /// The view it was committed in (0 for a head taken over at start-up).
    pub view: u64,
}

/// A cloneable handle to the committed head: one writer (the orchestrator),
/// any number of readers.
#[derive(Clone, Debug)]
pub struct CommittedHeadHandle {
    sender: Arc<watch::Sender<Option<CommittedHead>>>,
}

impl Default for CommittedHeadHandle {
    fn default() -> Self {
        Self {
            sender: Arc::new(watch::Sender::new(None)),
        }
    }
}

impl CommittedHeadHandle {
    /// Publishes `head`; readers are woken only when it changes.
    pub fn publish(&self, head: CommittedHead) {
        self.sender.send_if_modified(|current| {
            if *current == Some(head) {
                return false;
            }
            *current = Some(head);
            true
        });
    }

    /// The committed head, once one was published.
    pub fn current(&self) -> Option<CommittedHead> {
        *self.sender.borrow()
    }

    /// A receiver woken on every change.
    pub fn subscribe(&self) -> watch::Receiver<Option<CommittedHead>> {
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
        handle.publish(head);
        rx.changed().await.unwrap();
        assert_eq!(*rx.borrow_and_update(), Some(head));
        handle.publish(head);
        assert!(
            !rx.has_changed().unwrap(),
            "republishing the same head wakes nobody"
        );
        assert_eq!(handle.current(), Some(head));
    }
}
