//! Connection allowlist for Profile-1 validators (flood ruling phase 1,
//! 2026-12-16).
//!
//! A Profile-1 validator accepts and dials connections only with configured
//! peer ids: the validator members and the operator's own relays, followers
//! and observers. It is enforced at the connection by libp2p's
//! `allow_block_list` behaviour, declared first in [`N42Behaviour`], so a
//! refused peer never gets a stream: no gossip, no IDONTWANT, no
//! duplicate-cache entry, no request-response, no direct stream.
//!
//! The list comes from static config, by peer id, never by IP:
//! - `N42_PEER_ALLOWLIST_MEMBERS`: the validator members, comma separated,
//!   each `<validator index>=<peer id>` (or a bare peer id, logged with no
//!   index). A member unconnected for more than
//!   [`MEMBER_UNCONNECTED_AFTER`] is an ERROR line (a stale peer id is the
//!   expected operator mistake).
//! - `N42_PEER_ALLOWLIST_EXTRA`: the operator's relays, followers and
//!   observers. Allowed; not watched.
//!
//! Both empty on a Profile-1 validator: the node starts without an allowlist
//! (the frozen launchers pass none), logs an ERROR line every
//! [`EMPTY_ERROR_EVERY`] and sets `n42_peer_allowlist_peers` to 0.
//!
//! The QUIC StarHub that phones use is its own endpoint, not this swarm, so
//! the allowlist does not touch it.
//!
//! [`N42Behaviour`]: crate::transport::N42Behaviour

use libp2p::PeerId;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// Environment variable naming the validator members' peer ids.
pub const MEMBERS_ENV: &str = "N42_PEER_ALLOWLIST_MEMBERS";
/// Environment variable naming the operator's relays, followers and observers.
pub const EXTRA_ENV: &str = "N42_PEER_ALLOWLIST_EXTRA";

/// How long a configured member may be unconnected before an ERROR line.
pub const MEMBER_UNCONNECTED_AFTER: Duration = Duration::from_secs(60);
/// How often the missing-list ERROR (and a still-unconnected member's ERROR)
/// is repeated.
pub const EMPTY_ERROR_EVERY: Duration = Duration::from_secs(60);

/// The configured allowlist.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerAllowlist {
    /// Validator members (watched for connection).
    pub members: Vec<PeerId>,
    /// The validator index given for a member (`<index>=<peer id>`).
    pub member_index: HashMap<PeerId, u32>,
    /// The operator's relays, followers and observers.
    pub extra: Vec<PeerId>,
}

impl PeerAllowlist {
    /// Parses the two comma-separated lists. An entry that is not a peer id is
    /// an error: a node must not start with a list it did not read in full.
    pub fn parse(members: &str, extra: &str) -> Result<Self, String> {
        let mut member_index = HashMap::new();
        let mut ids = Vec::new();
        for entry in members.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let (index, id) = match entry.split_once('=') {
                Some((index, id)) => {
                    let index = index.trim().parse::<u32>().map_err(|error| {
                        format!("{MEMBERS_ENV}: `{entry}`: bad validator index: {error}")
                    })?;
                    (Some(index), id.trim())
                }
                None => (None, entry),
            };
            let peer = parse_ids(MEMBERS_ENV, id)?;
            let Some(peer) = peer.first().copied() else {
                return Err(format!("{MEMBERS_ENV}: `{entry}` names no peer id"));
            };
            if let Some(index) = index
                && member_index
                    .insert(peer, index)
                    .is_some_and(|old| old != index)
            {
                return Err(format!("{MEMBERS_ENV}: {peer} given two validator indices"));
            }
            if !ids.contains(&peer) {
                ids.push(peer);
            }
        }
        Ok(Self {
            members: ids,
            member_index,
            extra: parse_ids(EXTRA_ENV, extra)?,
        })
    }

    /// Reads [`MEMBERS_ENV`] and [`EXTRA_ENV`] (unset counts as empty).
    pub fn from_env() -> Result<Self, String> {
        Self::parse(
            &std::env::var(MEMBERS_ENV).unwrap_or_default(),
            &std::env::var(EXTRA_ENV).unwrap_or_default(),
        )
    }

    /// No peer configured: the node runs without an allowlist.
    pub fn is_empty(&self) -> bool {
        self.members.is_empty() && self.extra.is_empty()
    }

    /// Every allowed peer id, without `local` (a shared list names the node
    /// itself).
    pub fn allowed(&self, local: &PeerId) -> HashSet<PeerId> {
        self.members
            .iter()
            .chain(&self.extra)
            .filter(|peer| *peer != local)
            .copied()
            .collect()
    }
}

fn parse_ids(name: &str, raw: &str) -> Result<Vec<PeerId>, String> {
    let mut out = Vec::new();
    for entry in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let peer = entry
            .parse::<PeerId>()
            .map_err(|error| format!("{name}: `{entry}` is not a peer id: {error}"))?;
        if !out.contains(&peer) {
            out.push(peer);
        }
    }
    Ok(out)
}

/// What the watch reports on a tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Alarm {
    /// No list configured on a Profile-1 validator.
    NoList,
    /// A configured member unconnected for at least the given time.
    MemberUnconnected {
        peer: PeerId,
        index: Option<u32>,
        for_secs: u64,
    },
}

/// The ERROR conditions of ruling point 3, as a pure tick over "is this peer
/// connected now".
#[derive(Debug)]
pub struct AllowlistWatch {
    empty: bool,
    last_no_list: Option<Instant>,
    /// Per member: unconnected since, and the last ERROR line.
    members: HashMap<PeerId, (Option<Instant>, Option<Instant>)>,
    member_index: HashMap<PeerId, u32>,
}

impl AllowlistWatch {
    /// A watch over `list`'s members (without `local`), starting at `now`.
    pub fn new(list: &PeerAllowlist, local: &PeerId, now: Instant) -> Self {
        Self {
            empty: list.is_empty(),
            last_no_list: None,
            members: list
                .members
                .iter()
                .filter(|peer| *peer != local)
                .map(|peer| (*peer, (Some(now), None)))
                .collect(),
            member_index: list.member_index.clone(),
        }
    }

    /// Whether the list is empty (the node runs without an allowlist).
    pub fn is_empty(&self) -> bool {
        self.empty
    }

    /// Members currently unconnected (for the gauge).
    pub fn unconnected(&self) -> usize {
        self.members
            .values()
            .filter(|(since, _)| since.is_some())
            .count()
    }

    /// Updates connection state and returns the ERROR lines due now.
    pub fn tick(&mut self, now: Instant, is_connected: impl Fn(&PeerId) -> bool) -> Vec<Alarm> {
        let mut alarms = Vec::new();
        if self.empty {
            let due = self
                .last_no_list
                .is_none_or(|last| now.duration_since(last) >= EMPTY_ERROR_EVERY);
            if due {
                self.last_no_list = Some(now);
                alarms.push(Alarm::NoList);
            }
            return alarms;
        }
        let mut peers: Vec<_> = self.members.keys().copied().collect();
        peers.sort();
        for peer in peers {
            let entry = self.members.get_mut(&peer).expect("listed above");
            if is_connected(&peer) {
                *entry = (None, None);
                continue;
            }
            let since = *entry.0.get_or_insert(now);
            let down = now.duration_since(since);
            let repeat_due = entry
                .1
                .is_none_or(|last| now.duration_since(last) >= EMPTY_ERROR_EVERY);
            if down >= MEMBER_UNCONNECTED_AFTER && repeat_due {
                entry.1 = Some(now);
                alarms.push(Alarm::MemberUnconnected {
                    peer,
                    index: self.member_index.get(&peer).copied(),
                    for_secs: down.as_secs(),
                });
            }
        }
        alarms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer() -> PeerId {
        PeerId::random()
    }

    #[test]
    fn parse_reads_both_lists_and_refuses_a_bad_entry() {
        let (a, b, c) = (peer(), peer(), peer());
        let list = PeerAllowlist::parse(&format!(" {a}, {b},{a} "), &format!("{c}")).unwrap();
        assert_eq!(list.members, vec![a, b]);
        assert_eq!(list.extra, vec![c]);
        assert_eq!(list.allowed(&b), HashSet::from([a, c]));
        assert!(PeerAllowlist::parse("", " , ").unwrap().is_empty());
        let error = PeerAllowlist::parse(&format!("{a},not-a-peer"), "").unwrap_err();
        assert!(error.contains(MEMBERS_ENV) && error.contains("not-a-peer"));
        let indexed = PeerAllowlist::parse(&format!("3={a}, {b}"), "").unwrap();
        assert_eq!(indexed.members, vec![a, b]);
        assert_eq!(indexed.member_index, HashMap::from([(a, 3)]));
        assert!(PeerAllowlist::parse(&format!("x={a}"), "").is_err());
        assert!(PeerAllowlist::parse(&format!("1={a},2={a}"), "").is_err());
    }

    #[test]
    fn an_empty_list_alarms_once_a_minute() {
        let t0 = Instant::now();
        let mut watch = AllowlistWatch::new(&PeerAllowlist::default(), &peer(), t0);
        assert_eq!(watch.tick(t0, |_| false), vec![Alarm::NoList]);
        assert!(
            watch
                .tick(t0 + Duration::from_secs(59), |_| false)
                .is_empty()
        );
        assert_eq!(
            watch.tick(t0 + Duration::from_secs(60), |_| false),
            vec![Alarm::NoList]
        );
    }

    #[test]
    fn a_member_unconnected_past_a_minute_alarms_and_clears_on_connect() {
        let (local, up, stale) = (peer(), peer(), peer());
        let list =
            PeerAllowlist::parse(&format!("0={local},1={up},2={stale}"), &peer().to_string())
                .unwrap();
        let t0 = Instant::now();
        let mut watch = AllowlistWatch::new(&list, &local, t0);
        let connected = |p: &PeerId| *p == up;
        assert!(
            watch
                .tick(t0 + Duration::from_secs(30), connected)
                .is_empty()
        );
        assert_eq!(watch.unconnected(), 1, "the node itself is not watched");
        assert_eq!(
            watch.tick(t0 + Duration::from_secs(61), connected),
            vec![Alarm::MemberUnconnected {
                peer: stale,
                index: Some(2),
                for_secs: 61
            }]
        );
        assert!(
            watch
                .tick(t0 + Duration::from_secs(90), connected)
                .is_empty()
        );
        assert_eq!(
            watch.tick(t0 + Duration::from_secs(121), connected).len(),
            1
        );
        // Connected, then lost again: the minute starts over.
        assert!(
            watch
                .tick(t0 + Duration::from_secs(130), |_| true)
                .is_empty()
        );
        assert_eq!(watch.unconnected(), 0);
        assert!(
            watch
                .tick(t0 + Duration::from_secs(140), connected)
                .is_empty()
        );
        assert!(
            watch
                .tick(t0 + Duration::from_secs(199), connected)
                .is_empty()
        );
        assert_eq!(
            watch.tick(t0 + Duration::from_secs(200), connected).len(),
            1
        );
    }
}
