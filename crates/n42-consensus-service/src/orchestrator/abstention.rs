//! The end of an abstention behind everything that has arrived.
//!
//! When the engine shows that its abstention could end, the network is asked
//! to hand up what it holds, and marks the end of it on both event channels
//! ([`NetworkEvent::ArrivalsHandedUp`]). Once both marks are handled, all that
//! had arrived when the question was asked is handled too, and the engine may
//! end the abstention, with a floor over what it has seen by then. Messages
//! that come later are behind the marks and delay nothing. After an end that
//! failed the question is asked anew.
//!
//! A given floor lies above all that this key may have signed: what a lost message of
//! another member showed is not needed, as long as no own message lies above the floor.
//! Otherwise a message that was lost before it was checked cannot be handled any more: the
//! collected floor is given up, and a new one is collected from a new round of
//! view reports, after a pause. What a peer sent beyond its own places counts as
//! not delivered and does not do this.

use super::*;
use crate::range_catchup::{ExtraQc, extra_qc};

/// How often an abstaining engine looks whether a block became durable, and
/// how long after a failed end the next one is tried.
pub(super) const END_RETRY: Duration = Duration::from_millis(500);
/// After this time an unanswered question is asked again.
const ASK_AGAIN: Duration = Duration::from_secs(5);

/// The question that is open.
#[derive(Debug)]
struct Open {
    ticket: u64,
    asked_at: Instant,
    /// The network has no service that could answer.
    unanswered: bool,
    /// The marks that were handled.
    consensus: bool,
    data: bool,
    /// Range replies that were being decoded when the data mark was handled.
    decoding: Option<Arc<()>>,
    all_checked: bool,
    /// No message was lost of which nobody knows whether this key signed it.
    own_checked: bool,
}

#[derive(Debug, Default)]
pub(super) struct ArrivalWait {
    last_ticket: u64,
    open: Option<Open>,
    /// Not asked before this time.
    retry_at: Option<Instant>,
    /// When the engine looks at the durable blocks next.
    pub(super) check_at: Option<Instant>,
}

impl ArrivalWait {
    /// Whether only the data channel still holds up the end.
    pub(super) fn waits_for_data(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|open| open.consensus && !open.data && !open.unanswered)
    }
}

impl ConsensusService {
    /// Asks the network, or ends the abstention when all is handled. Called in
    /// every turn of the event loop.
    pub(super) fn drive_abstention_end(&mut self) {
        self.drive_abstention_end_at(Instant::now());
    }

    pub(super) fn drive_abstention_end_at(&mut self, now: Instant) {
        if !self.engine.is_abstaining() {
            self.arrivals.open = None;
            return;
        }
        if self.arrivals.open.is_none() {
            let early = self.arrivals.retry_at.is_some_and(|at| now < at);
            if early || !self.engine.abstention_end_due() {
                return;
            }
            self.ask_for_arrivals(now);
        }
        if !self.arrivals_are_handled() {
            if let Some(open) = &mut self.arrivals.open
                && !open.unanswered
                && now.duration_since(open.asked_at) >= ASK_AGAIN
            {
                open.asked_at = now;
                let ticket = open.ticket;
                warn!(target: "n42::cl::rejoin", ticket, "abstaining: the messages that had arrived are not all handled yet; asking again");
                if let Err(error) = self.network.mark_arrivals(ticket) {
                    debug!(target: "n42::cl::rejoin", ticket, %error, "could not ask for the arrived messages");
                }
            }
            return;
        }
        let Some(open) = self.arrivals.open.take() else {
            return;
        };
        let barred = !open.all_checked && self.engine.lose_unchecked_message(!open.own_checked);
        if !barred && !open.own_checked {
            warn!(target: "n42::cl::rejoin", ticket = open.ticket, "abstaining: the signature of a message that names this node's own key could not be checked; the given floor ends nothing in this process, a restart checks anew");
            self.engine.distrust_given_floor();
            self.collect_view_reports_again();
        } else if barred {
            warn!(target: "n42::cl::rejoin", ticket = open.ticket, may_collect = self.engine.may_collect_floor(), "abstaining: a message that had arrived was lost before it was checked; the vote floor counts no more, only one collected anew from view reports does");
            self.collect_view_reports_again();
        } else if !self.engine.end_abstention() {
            self.arrivals.retry_at = Some(now + END_RETRY);
        }
    }

    fn ask_for_arrivals(&mut self, now: Instant) {
        let ticket = self.arrivals.last_ticket + 1;
        let unanswered = match self.network.mark_arrivals(ticket) {
            Ok(()) => false,
            // Nobody is behind the channels; what they hold is handled first.
            Err(n42_network::NetworkError::ChannelClosed) => true,
            Err(error) => {
                debug!(target: "n42::cl::rejoin", ticket, %error, "could not ask for the arrived messages");
                self.arrivals.retry_at = Some(now + END_RETRY);
                return;
            }
        };
        self.arrivals.last_ticket = ticket;
        self.arrivals.open = Some(Open {
            ticket,
            asked_at: now,
            unanswered,
            consensus: self.consensus_event_rx.is_none(),
            data: false,
            decoding: None,
            all_checked: true,
            own_checked: true,
        });
    }

    /// Whether all that had arrived when the open question was asked is
    /// handled.
    fn arrivals_are_handled(&mut self) -> bool {
        let Some(open) = &mut self.arrivals.open else {
            return false;
        };
        if open.unanswered {
            let empty = self.consensus_backlog.is_empty()
                && self
                    .consensus_event_rx
                    .as_ref()
                    .is_none_or(|rx| rx.is_empty())
                && self.net_event_rx.is_empty();
            if !empty {
                return false;
            }
            open.data = true;
        } else if !open.data || !(open.consensus || self.consensus_event_rx.is_none()) {
            return false;
        }
        let decoding = open
            .decoding
            .get_or_insert_with(|| self.range_decoded.running_now());
        // First the tasks, then what they sent.
        Arc::strong_count(decoding) == 1
            && (self.range_decoded.rx.is_empty() || !self.range_catchup.is_active())
    }

    /// A mark of the network was handled.
    pub(super) fn note_arrivals_handed_up(
        &mut self,
        ticket: u64,
        data: bool,
        all_checked: bool,
        own_checked: bool,
    ) {
        let Some(open) = &mut self.arrivals.open else {
            return;
        };
        if open.ticket != ticket {
            return;
        }
        match data {
            true => open.data = true,
            false => open.consensus = true,
        }
        open.all_checked &= all_checked;
        open.own_checked &= own_checked;
    }

    /// A verified certificate leads to `view`: the floor of an abstaining
    /// engine covers it.
    pub(super) fn note_shown_view(&mut self, view: u64) {
        if self.engine.is_abstaining() {
            self.engine.note_stored_view(view);
        }
    }

    /// Notes the certificate in the header of a received block. Such a
    /// certificate moves neither the view nor the lock.
    pub(super) fn note_certificate_in_header(&mut self, extra: &[u8]) {
        let abstaining = self.engine.is_abstaining();
        if !abstaining && !self.engine.watches_own_key() {
            return;
        }
        let ExtraQc::Present(qc) = extra_qc(extra) else {
            return;
        };
        if let Ok(qc) = n42_network::quorum_certificate_from_h2(qc.clone()) {
            self.engine.note_own_key_in_qc(&qc);
        }
        if !abstaining || qc.view < self.engine.current_view() {
            return;
        }
        let check = range_sync::range_qc_check(
            &self.engine,
            self.epoch_schedule.as_ref(),
            self.h2_v4_identity,
            self.profile1.as_ref().map(|gate| gate.validators()),
            &qc,
        );
        self.note_shown_view(range_sync::view_entered_on(&qc, check));
    }
}
