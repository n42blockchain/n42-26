//! Tells the engine when all messages that had arrived at a moment are handed
//! up ([`NetworkCommand::MarkArrivals`]).
//!
//! Every message that waits for a check, or is being checked, holds an
//! [`Arrival`] of its generation. A ticket closes the generation and opens the
//! next one, so what comes later belongs to no open ticket. When the last
//! `Arrival` of a generation is gone, its messages were handed up, refused or
//! dropped, whatever the way, and the ticket is answered behind them.

use super::{NetworkEvent, NetworkService};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;

#[derive(Debug, Default)]
struct Generation {
    /// A message of it was dropped before its certificates were looked at.
    unchecked: AtomicBool,
}

/// Held by a message until it is handed up or dropped.
#[derive(Debug)]
pub(super) struct Arrival(Arc<Generation>);

impl Arrival {
    /// The message is dropped before its certificates were looked at.
    pub(super) fn not_checked(&self) {
        self.0.unchecked.store(true, Ordering::Release);
    }
}

impl Drop for Arrival {
    fn drop(&mut self) {
        // The thread that checked the message breaks off.
        if std::thread::panicking() {
            self.not_checked();
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Arrivals {
    current: Arc<Generation>,
    /// Open tickets, the oldest first.
    tickets: VecDeque<(u64, Arc<Generation>)>,
}

impl Arrivals {
    /// For a message that arrives now.
    pub(super) fn arrival(&self) -> Arrival {
        Arrival(self.current.clone())
    }

    pub(super) fn mark(&mut self, ticket: u64) {
        if self.tickets.iter().any(|(open, _)| *open == ticket) {
            return;
        }
        let closed = std::mem::take(&mut self.current);
        self.tickets.push_back((ticket, closed));
    }

    /// The oldest ticket when nothing of it waits any more, and whether all of
    /// it was checked.
    fn done(&mut self) -> Option<(u64, bool)> {
        let (_, generation) = self.tickets.front()?;
        if Arc::strong_count(generation) > 1 {
            return None;
        }
        let (ticket, generation) = self.tickets.pop_front()?;
        // Pairs with the release of the last `Arrival` on another thread.
        std::sync::atomic::fence(Ordering::Acquire);
        Some((ticket, !generation.unchecked.load(Ordering::Acquire)))
    }
}

impl NetworkService {
    /// Answers the tickets that are done, on both event channels.
    pub(super) fn answer_tickets(&mut self) {
        while let Some((ticket, all_checked)) = self.arrivals.done() {
            for data in [false, true] {
                self.emit_last(NetworkEvent::ArrivalsHandedUp {
                    ticket,
                    data,
                    all_checked,
                });
            }
        }
    }

    /// Sends a marker behind every event sent before, those of the backlog
    /// included. It always has room.
    fn emit_last(&mut self, event: NetworkEvent) {
        let data = matches!(event, NetworkEvent::ArrivalsHandedUp { data: true, .. });
        let (tx, backlog) = match data {
            false => (&self.consensus_event_tx, &mut self.pending_reliable_events),
            true => (&self.event_tx, &mut self.pending_data_events),
        };
        if !backlog.is_empty() {
            backlog.push_back(event);
        } else if let Err(mpsc::error::TrySendError::Full(event)) = tx.try_send(event) {
            backlog.push_back(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ticket waits for the messages before it alone, and tells when one of
    /// them was dropped unchecked.
    #[test]
    fn a_ticket_waits_for_what_came_before_it() {
        let mut arrivals = Arrivals::default();
        let (first, second) = (arrivals.arrival(), arrivals.arrival());
        arrivals.mark(1);
        arrivals.mark(1);
        let later = arrivals.arrival();
        drop(first);
        assert_eq!(arrivals.done(), None);
        drop(second);
        assert_eq!(arrivals.done(), Some((1, true)));

        arrivals.mark(2);
        assert_eq!(arrivals.done(), None);
        let broken = std::thread::spawn(move || {
            let _held = later;
            panic!("a check breaks off");
        });
        assert!(broken.join().is_err());
        assert_eq!(arrivals.done(), Some((2, false)));
        arrivals.mark(3);
        assert_eq!(arrivals.done(), Some((3, true)));
    }
}
