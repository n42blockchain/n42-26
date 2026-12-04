//! The leader's seal and publish permits.
//!
//! A leader's block is built and sealed in a spawned task, away from the
//! engine. Before the task seals a Profile-1 header it asks the orchestrator
//! for a seal permit (the engine may still propose in the view, and the view
//! is reserved durably); before any copy of the sealed block leaves the node
//! it asks for a publish permit, which is granted only once the engine has
//! signed the Proposal for exactly this block. A refused, discarded or
//! unanswered request is a refusal: the block is neither sent nor imported.

use alloy_primitives::B256;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

use super::PayloadBuildReady;

/// How long a task waits for its permit. A payload built ahead of its view
/// waits until the view starts; past this the block is dropped.
pub(super) const PERMIT_WAIT: Duration = Duration::from_secs(60);

/// Outstanding permit requests, keyed by block hash.
#[derive(Debug, Default)]
pub(crate) struct PublishGate {
    waiters: Mutex<HashMap<B256, oneshot::Sender<bool>>>,
}

impl PublishGate {
    fn waiters(&self) -> std::sync::MutexGuard<'_, HashMap<B256, oneshot::Sender<bool>>> {
        self.waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Registers a request for `block`; the answer arrives on the receiver.
    /// A request registered again replaces (and so refuses) the earlier one.
    pub(super) fn register(&self, block: B256) -> oneshot::Receiver<bool> {
        let (tx, rx) = oneshot::channel();
        if let Some(previous) = self.waiters().insert(block, tx) {
            let _ = previous.send(false);
        }
        rx
    }

    /// Answers the request for `block`. Returns whether one was waiting.
    pub(super) fn decide(&self, block: B256, allowed: bool) -> bool {
        match self.waiters().remove(&block) {
            Some(waiter) => waiter.send(allowed).is_ok(),
            None => false,
        }
    }

    /// Drops the request for `block` (the task gave up waiting).
    pub(super) fn forget(&self, block: B256) {
        self.waiters().remove(&block);
    }

    /// Number of requests waiting for an answer.
    #[cfg(test)]
    pub(super) fn pending(&self) -> usize {
        self.waiters().len()
    }
}

/// Sends `ready` to the orchestrator and waits for its permit. Anything but
/// an explicit grant is a refusal.
pub(super) async fn ask(
    gate: &PublishGate,
    block_ready_tx: &mpsc::Sender<PayloadBuildReady>,
    ready: PayloadBuildReady,
    wait: Duration,
) -> bool {
    let answer = gate.register(ready.block_hash);
    if block_ready_tx.send(ready).await.is_err() {
        gate.forget(ready.block_hash);
        return false;
    }
    match tokio::time::timeout(wait, answer).await {
        Ok(Ok(allowed)) => allowed,
        Ok(Err(_)) => false,
        Err(_) => {
            gate.forget(ready.block_hash);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decide_answers_once_and_unknown_blocks_are_ignored() {
        let gate = PublishGate::default();
        let block = B256::repeat_byte(1);
        let mut rx = gate.register(block);
        assert!(!gate.decide(B256::repeat_byte(2), true));
        assert!(gate.decide(block, true));
        assert_eq!(rx.try_recv(), Ok(true));
        assert!(!gate.decide(block, true), "answered already");
        assert_eq!(gate.pending(), 0);
    }

    #[test]
    fn a_second_request_refuses_the_first() {
        let gate = PublishGate::default();
        let block = B256::repeat_byte(3);
        let mut first = gate.register(block);
        let mut second = gate.register(block);
        assert_eq!(first.try_recv(), Ok(false));
        assert!(gate.decide(block, true));
        assert_eq!(second.try_recv(), Ok(true));
    }
}
