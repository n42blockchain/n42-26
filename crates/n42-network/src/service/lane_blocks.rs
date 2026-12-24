//! Bounds the blocks that wait for the engine in the consensus lane of Profile
//! 1, those in its backlog included. The first block of a peer always fits; one
//! beyond the bounds is not handed up. All unlisted peers count as one.

use super::{Backlogged, NetworkEvent};
use libp2p::PeerId;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// A number of blocks and their bytes.
type Room = (usize, usize);

/// Blocks nobody asked for, by topic, push and announcement.
pub(super) const IN_ALL: Room = (64, 512 << 20);
pub(super) const PER_PEER: Room = (16, 128 << 20);
/// Blocks that were asked for. They count apart, and a peer may use all of it.
pub(super) const ASKED: Room = (256, 512 << 20);
/// Blocks that found no room are told of in a line at most this often.
const LINE_EVERY: Duration = Duration::from_secs(1);

/// The listed peer that delivered a block, `None` for all others, and whether
/// the block was asked for.
type Whose = (Option<PeerId>, bool);
type Held = Arc<Mutex<HashMap<Whose, Room>>>;

/// The bytes of a block that is handed up. Its room in the lane is given back
/// when they are taken out or dropped.
#[derive(Debug)]
pub struct BlockBytes {
    bytes: Vec<u8>,
    /// Where it is counted, and with how many bytes.
    place: Option<(Held, Whose, usize)>,
}

impl BlockBytes {
    pub fn into_vec(mut self) -> Vec<u8> {
        std::mem::take(&mut self.bytes)
    }
}

impl From<Vec<u8>> for BlockBytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self { bytes, place: None }
    }
}

impl std::ops::Deref for BlockBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for BlockBytes {
    fn drop(&mut self) {
        let Some((held, of, bytes)) = self.place.take() else {
            return;
        };
        let mut held = held.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(own) = held.get_mut(&of) {
            *own = (own.0 - 1, own.1 - bytes);
            if own.0 == 0 {
                held.remove(&of);
            }
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct LaneBlocks {
    held: Held,
    logged: Option<Instant>,
}

impl LaneBlocks {
    /// Gives a block its room; `None` for one that has it and for any other
    /// event, otherwise what is to be told of the block.
    pub(super) fn refuse(
        &mut self,
        event: &mut NetworkEvent,
        listed: impl Fn(&PeerId) -> bool,
    ) -> Option<Backlogged> {
        let (source, asked, block) = match event {
            NetworkEvent::Gov5Block { source, rlp } => (*source, false, rlp),
            NetworkEvent::BlockAnnouncement { source, data } => (*source, false, data),
            NetworkEvent::Gov5BlockFetched { source, rlp, .. } => (*source, true, rlp),
            _ => return None,
        };
        let of = (listed(&source).then_some(source), asked);
        let bytes = block.len();
        let fits = |used: Room, bound: Room| used.0 < bound.0 && used.1 + bytes <= bound.1;
        let [per_peer, in_all] = if asked {
            [ASKED; 2]
        } else {
            [PER_PEER, IN_ALL]
        };
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let own = held.get(&of).copied().unwrap_or_default();
        let all = held
            .iter()
            .filter(|((_, kind), _)| *kind == asked)
            .fold((0, 0), |sum, (_, used)| (sum.0 + used.0, sum.1 + used.1));
        let own_room = fits(own, per_peer);
        if own.0 == 0 || own_room && fits(all, in_all) {
            held.insert(of, (own.0 + 1, own.1 + bytes));
            block.place = Some((self.held.clone(), of, bytes));
            return None;
        }
        drop(held);
        metrics::counter!("n42_network_lane_blocks_dropped_total").increment(1);
        let now = Instant::now();
        if self.logged.is_none_or(|at| now - at >= LINE_EVERY) {
            self.logged = Some(now);
            tracing::warn!(target: "n42::net", %source, asked, bytes,
                waiting = all.0, waiting_bytes = all.1,
                "no room for a block in the lane to the engine; it is not handed up (at most one line a second)");
        }
        Some(if own_room {
            Backlogged::Lost
        } else {
            Backlogged::Dropped
        })
    }
}
