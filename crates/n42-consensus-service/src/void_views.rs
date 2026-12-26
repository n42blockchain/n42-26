//! The start with `--consensus.void-views` ([`n42_consensus::void_views`]): the flag, the
//! file that keeps its value beside the vote log, and what a start holds it against.
//!
//! The value is taken once. It is written before the network opens, holds without the flag
//! from then on, and no other value is taken in its place. A start with something of a void
//! view in its files is refused, and nothing is cleaned up.

use crate::persistence::{self, ConsensusSnapshot};
use crate::view_entry::load_view_entry;
use alloy_consensus::Header;
use alloy_primitives::B256;
use n42_consensus::EntryCertificate;
use n42_consensus::void_views::VoidViews;
use n42_primitives::consensus::QuorumCertificate;
use std::ffi::OsString;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// `--consensus.void-views NUMBER:HASH:L:F`: the start head, the view of the CommitQC on it
/// and the vote floor. No certificate or block of a view above `L` and up to `F` counts.
pub const VOID_VIEWS_FLAG: &str = "--consensus.void-views";

/// Beside the vote log.
pub const VOID_VIEWS_FILE: &str = "void_views.txt";

/// How many heights above the start head are searched for the CommitQC on it.
const CHILDREN: u64 = 8;

static GIVEN: OnceLock<VoidViews> = OnceLock::new();

/// The value of this command. Called once, before the node starts.
pub fn set_given(range: VoidViews) {
    let _ = GIVEN.set(range);
}

pub fn given() -> Option<VoidViews> {
    GIVEN.get().copied()
}

/// Takes [`VOID_VIEWS_FLAG`] and its value out of the command line.
pub fn take_void_views_flag(
    args: impl IntoIterator<Item = OsString>,
) -> Result<(Vec<OsString>, Option<VoidViews>), String> {
    let (mut rest, mut range) = (Vec::new(), None);
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let after = (arg.to_str()).and_then(|arg| arg.strip_prefix(VOID_VIEWS_FLAG));
        let value = match after {
            Some("") => args.next().and_then(|value| value.into_string().ok()),
            Some(value) if value.starts_with('=') => Some(value[1..].to_owned()),
            _ => {
                rest.push(arg);
                continue;
            }
        };
        let value = value.ok_or_else(|| format!("{VOID_VIEWS_FLAG} has no value"))?;
        let given = (value.parse()).map_err(|error| format!("{VOID_VIEWS_FLAG}: {error}"))?;
        if range.replace(given).is_some() {
            return Err(format!("{VOID_VIEWS_FLAG} is there twice"));
        }
    }
    Ok((rest, range))
}

pub fn path(beside: &Path) -> PathBuf {
    beside.with_file_name(VOID_VIEWS_FILE)
}

/// The value that an earlier start took, `None` without one.
pub fn load(beside: &Path) -> Result<Option<VoidViews>, String> {
    let path = path(beside);
    let said = |error: &dyn std::fmt::Display| format!("{}: {error}", path.display());
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            // Cut off, a view would read as a lower one: the line has its end.
            let line = (text.strip_suffix('\n')).ok_or_else(|| said(&"the file is cut off"))?;
            let range = line.parse().map_err(|error: String| said(&error))?;
            Ok(Some(range))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(said(&error)),
    }
}

/// Writes the value, whole and synced with its directory.
pub fn store(beside: &Path, range: &VoidViews) -> io::Result<()> {
    let path = path(beside);
    let tmp = path.with_extension("tmp");
    let mut file = std::fs::File::create(&tmp)?;
    writeln!(file, "{range}")?;
    file.sync_all()?;
    std::fs::rename(&tmp, &path)?;
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::File::open(dir)?.sync_all()
}

/// The range of a start, and whether it is new in this directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtStart {
    pub range: VoidViews,
    pub new: bool,
}

/// The range of this start: the one kept, or the one given. `floor` is the vote floor of the
/// command, `first_start` the head that it names for the first start of the whole chain.
/// Reads only.
pub fn range_of_a_start(
    beside: &Path,
    given: Option<VoidViews>,
    floor: Option<u64>,
    first_start: Option<(u64, B256)>,
) -> Result<Option<AtStart>, String> {
    let kept = load(beside)?;
    let (range, new) = match (kept, given) {
        (None, None) => return Ok(None),
        (Some(kept), Some(given)) if kept != given => {
            return Err(format!(
                "{VOID_VIEWS_FLAG} {given} was given, but this directory was started with {kept}; the value is never changed"
            ));
        }
        (Some(kept), _) => (kept, false),
        (None, Some(given)) => (given, true),
    };
    if let Some(floor) = floor.filter(|floor| *floor < range.through) {
        return Err(format!(
            "vote floor {floor} was given, but the void views {range} go up to {}: the least accepted floor is {}",
            range.through, range.through
        ));
    }
    if let Some((number, hash)) = first_start
        && (range.number > number || !range.admits_at(number, hash))
    {
        return Err(format!(
            "the first start is from block {number}:{hash:#x}, and the void views {range} name a start head above it or another block of its height"
        ));
    }
    Ok(Some(AtStart { range, new }))
}

/// The first certificate or vote of a void view in the files beside the vote log.
///
/// The view of a Timeout, a NewView or a TC, and the view entered, may be void: those were
/// signed and counted. A file that does not read is an error.
pub fn first_in_files(
    range: &VoidViews,
    vote_log_path: &Path,
    snapshot: Option<&ConsensusSnapshot>,
) -> Result<Option<String>, String> {
    let said = |error: io::Error| error.to_string();
    let mut found: Vec<(&str, u64)> = Vec::new();
    let mut certificate = |what, qc: &QuorumCertificate| found.push((what, qc.view));
    if let Some(qc) = persistence::load_durable_lock(vote_log_path).map_err(said)? {
        certificate("the lock", &qc);
    }
    if let Some(qc) = persistence::load_committed_head(vote_log_path).map_err(said)? {
        certificate("the committed head", &qc);
    }
    for qc in crate::waiting_commits::load_waiting_commits(
        &crate::waiting_commits::waiting_commits_path(vote_log_path),
    )
    .map_err(said)?
    {
        certificate("a waiting commit", &qc);
    }
    match load_view_entry(vote_log_path).certificate() {
        Some(EntryCertificate::Qc(qc)) => certificate("the entry record", &qc),
        Some(EntryCertificate::Tc(tc)) => certificate("the entry record", &tc.high_qc),
        Some(EntryCertificate::Jc(_)) | None => {}
    }
    if let Some(saved) = snapshot {
        certificate("the snapshot's lock", &saved.locked_qc);
        certificate("the snapshot's commit", &saved.last_committed_qc);
        found.push(("the snapshot's vote", saved.last_voted_view));
        found.push(("the snapshot's commit vote", saved.last_commit_voted_view));
    }
    if vote_log_path.try_exists().map_err(said)? {
        let log = persistence::load_vote_log_or_empty(vote_log_path).map_err(said)?;
        found.push(("a vote in the vote log", log.last_voted_view));
        found.push(("a commit vote in the vote log", log.last_commit_voted_view));
    }
    Ok(first_void(range, found))
}

/// The first of `found` with a void view, in words.
pub fn first_void<'a>(
    range: &VoidViews,
    found: impl IntoIterator<Item = (&'a str, u64)>,
) -> Option<String> {
    (found.into_iter())
        .find(|(_, view)| range.covers(*view))
        .map(|(what, view)| format!("{what} is of view {view}"))
}

/// The chain that is stored here.
pub struct Stored<'a> {
    /// The highest canonical block.
    pub tip: u64,
    /// The canonical block of a height, `None` where the store has none of its own.
    pub canonical: &'a dyn Fn(u64) -> Result<Option<(B256, Header)>, String>,
    /// The lowest height with a real header, those of an import's bundle included.
    pub lowest: u64,
    /// Number, hash and view of the block that the CommitQC of an import names.
    pub anchor: Option<(u64, B256, u64)>,
    /// Block and view of the CommitQCs in the files.
    pub commits: Vec<(B256, u64)>,
}

/// What a start says about the start head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Head {
    /// It is here, and `L` is the view of its CommitQC.
    Checked,
    /// The store begins above it.
    Below,
    /// The store ends below it; the first CommitQC on it is checked when it comes.
    NotYet,
    /// It is here, and no CommitQC on it: only a start with a kept value goes on.
    NoCommit,
}

impl Head {
    /// What the start says beside the range.
    pub fn line(self, range: &VoidViews) -> Option<String> {
        let what = match self {
            Self::Checked => return None,
            Self::Below => "is below this store and was not checked",
            Self::NotYet => "is not here yet",
            Self::NoCommit => "is here without its CommitQC",
        };
        Some(format!("void views: head {} {what}", range.number))
    }
}

/// The view and the QC in the header of a stored block.
fn views(header: &Header) -> Result<(u64, Option<(B256, u64)>), String> {
    let view = n42_network::gov5_header_view(header)
        .map_err(|error| format!("block {} carries no view: {error}", header.number))?;
    let qc = match crate::range_catchup::extra_qc(&header.extra_data) {
        crate::range_catchup::ExtraQc::Present(qc) => Some((qc.block_hash, qc.view)),
        _ => None,
    };
    Ok((view, qc))
}

/// Holds the range against the stored chain. `new`: no start took it here before.
pub fn hold_against_chain(
    range: &VoidViews,
    stored: &Stored<'_>,
    new: bool,
) -> Result<Head, String> {
    let head = range.number;
    let wrong_view = |view: u64| {
        format!(
            "the CommitQC on the start head {head}:{:#x} is of view {view}, and the void views {range} name {}",
            range.hash, range.after
        )
    };
    // The blocks after the start head: views rise along the chain, so the first one bounds
    // the others.
    let (mut commit, mut above) = (None, None);
    for number in head.saturating_add(1)..=head.saturating_add(CHILDREN).min(stored.tip) {
        let Some((_, header)) = (stored.canonical)(number)? else {
            continue;
        };
        if number.checked_sub(1) == Some(head) && header.parent_hash != range.hash {
            return Err(format!(
                "block {number} here names parent {:#x}, not the start head {:#x}",
                header.parent_hash, range.hash
            ));
        }
        let (view, qc) = views(&header)?;
        above = above.or(Some(view));
        let qc_view = qc.map(|(_, view)| view);
        if let Some(view) = [Some(view), qc_view]
            .into_iter()
            .flatten()
            .find(|view| range.covers(*view))
        {
            return Err(format!(
                "block {number} here is of a void view, or its CommitQC is: {view}"
            ));
        }
        commit = commit.or(qc
            .filter(|(hash, _)| *hash == range.hash)
            .map(|(_, view)| view));
    }
    if let Some((number, hash, view)) = stored.anchor {
        if range.covers(view) {
            return Err(format!("the CommitQC of the import is of view {view}"));
        }
        if number == head && hash != range.hash {
            return Err(format!(
                "block {head} of the import is {hash:#x}, and the void views name {:#x}",
                range.hash
            ));
        }
        commit = commit.or((number == head).then_some(view));
    }
    commit = commit.or_else(|| {
        let of_head = stored.commits.iter().find(|(hash, _)| *hash == range.hash);
        of_head.map(|(_, view)| *view)
    });
    if let Some(view) = commit.filter(|view| *view != range.after) {
        return Err(wrong_view(view));
    }
    let here = if head <= stored.tip {
        (stored.canonical)(head)?
    } else {
        None
    };
    if let Some((hash, _)) = &here
        && *hash != range.hash
    {
        return Err(format!(
            "block {head} here is {hash:#x}, and the void views name {:#x}",
            range.hash
        ));
    }
    if let Some((hash, header)) = &here {
        let view = views(header)?.0;
        if range.refuted_by_header(*hash, view) {
            return Err(format!(
                "the start head {head} is of view {view}, above the CommitQC view {}",
                range.after
            ));
        }
    }
    if commit.is_some() {
        return Ok(Head::Checked);
    }
    if here.is_some() {
        return if new {
            Err(format!(
                "the start head {head} is here without a CommitQC on it: its view cannot be held against {}",
                range.after
            ))
        } else {
            Ok(Head::NoCommit)
        };
    }
    if head > stored.tip {
        return Ok(Head::NotYet);
    }
    let lowest = match (stored.canonical)(stored.lowest)? {
        Some((_, header)) => views(&header)?.0,
        None => return Err(format!("block {} is missing", stored.lowest)),
    };
    let anchored = stored
        .anchor
        .is_some_and(|(_, _, view)| view > range.through);
    if stored.lowest > head && lowest > range.through && anchored {
        return Ok(Head::Below);
    }
    Err(format!(
        "the start head {head} is not here, and this store does not begin above view {} with a CommitQC above it",
        range.through
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use n42_consensus::VoteLogWriter as _;

    const HASH: B256 = B256::repeat_byte(0x11);
    const RANGE: VoidViews = VoidViews {
        number: 5,
        hash: HASH,
        after: 9,
        through: 128,
    };

    fn qc(view: u64) -> QuorumCertificate {
        QuorumCertificate {
            view,
            block_hash: HASH,
            ..QuorumCertificate::genesis()
        }
    }

    #[test]
    fn the_flag_is_taken_out_of_the_command() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        let value = RANGE.to_string();
        let both = format!("{VOID_VIEWS_FLAG}={value}");
        for given in [
            args(&["n", VOID_VIEWS_FLAG, &value, "x"]),
            args(&["n", &both, "x"]),
        ] {
            assert_eq!(
                take_void_views_flag(given),
                Ok((args(&["n", "x"]), Some(RANGE)))
            );
        }
        assert_eq!(take_void_views_flag(args(&["n"])), Ok((args(&["n"]), None)));
        for wrong in [
            args(&[VOID_VIEWS_FLAG]),
            args(&[VOID_VIEWS_FLAG, "1:2"]),
            args(&[&both, &both]),
        ] {
            assert!(take_void_views_flag(wrong).is_err());
        }
    }

    #[test]
    fn the_value_is_kept_and_never_changed() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("vote_log.bin");
        let start = |given, floor, first| range_of_a_start(&log, given, floor, first);
        assert_eq!(start(None, None, None), Ok(None));
        let taken = |new| Ok(Some(AtStart { range: RANGE, new }));
        assert_eq!(start(Some(RANGE), Some(128), Some((5, HASH))), taken(true));
        assert_eq!(start(Some(RANGE), None, Some((6, B256::ZERO))), taken(true));
        assert!(start(Some(RANGE), Some(127), None).is_err());
        assert!(start(Some(RANGE), None, Some((4, HASH))).is_err());
        assert!(start(Some(RANGE), None, Some((5, B256::ZERO))).is_err());

        store(&log, &RANGE).unwrap();
        assert_eq!(start(None, None, None), taken(false));
        assert_eq!(start(Some(RANGE), Some(200), None), taken(false));
        assert!(start(None, Some(127), None).is_err());
        let wider = VoidViews {
            through: 129,
            ..RANGE
        };
        assert!(
            start(Some(wider), None, None)
                .unwrap_err()
                .contains("never changed")
        );
        // Cut off, it would be a narrower range.
        let text = std::fs::read_to_string(path(&log)).unwrap();
        std::fs::write(path(&log), &text[..text.len() - 2]).unwrap();
        assert!(start(None, None, None).is_err());
    }

    #[test]
    fn a_certificate_or_a_vote_of_the_range_is_found_in_every_file() {
        type Fill = fn(&Path, u64);
        let places: [(&str, Fill); 5] = [
            ("the lock", |log, view| {
                let log = persistence::FileVoteLog::open(log.to_owned()).unwrap();
                log.record_lock_ext(&qc(view), None).unwrap();
            }),
            ("the committed head", |log, view| {
                let bytes = persistence::encode_committed_head(&qc(view)).unwrap();
                std::fs::write(persistence::committed_head_path(log), bytes).unwrap();
            }),
            ("a waiting commit", |log, view| {
                let path = crate::waiting_commits::waiting_commits_path(log);
                crate::waiting_commits::write_waiting_commits(&path, &[qc(view)]).unwrap();
            }),
            ("a vote in the vote log", |log, view| {
                let log = persistence::FileVoteLog::open(log.to_owned()).unwrap();
                log.record_vote(view).unwrap();
            }),
            ("a commit vote in the vote log", |log, view| {
                let log = persistence::FileVoteLog::open(log.to_owned()).unwrap();
                log.record_commit_vote(view).unwrap();
            }),
        ];
        for (place, fill) in places {
            for (view, void) in [(9, false), (10, true), (128, true), (129, false)] {
                let dir = tempfile::tempdir().unwrap();
                let log = dir.path().join("vote_log.bin");
                fill(&log, view);
                let found = first_in_files(&RANGE, &log, None).unwrap();
                let expected = void.then(|| format!("{place} is of view {view}"));
                assert_eq!(found, expected);
            }
        }
    }

    type Chain = Vec<(u64, u64, Option<(B256, u64)>)>;

    /// Blocks of number, view and the block and view of the QC inside.
    fn hold(
        blocks: &Chain,
        anchor: Option<(u64, B256, u64)>,
        commits: &[(B256, u64)],
        new: bool,
    ) -> Result<Head, String> {
        let canonical = |number: u64| {
            let Some((_, view, qc)) = blocks.iter().find(|(n, ..)| *n == number) else {
                return Ok(None);
            };
            let parent_hash = qc.map_or(B256::ZERO, |(hash, _)| hash);
            let qc = qc.map(|(hash, view)| {
                n42_network::h2_wire::encode_h2_qc(&n42_network::h2_wire::H2QuorumCertificate {
                    view,
                    block_hash: hash,
                    aggregate_signature: vec![1; 96],
                    signers_bitmap: vec![1, 0, 1],
                })
                .unwrap()
            });
            let mut extra = b"N42H".to_vec();
            extra.extend(view.to_le_bytes());
            extra.extend(qc.unwrap_or_default());
            extra.extend([0; 96]);
            let header = Header {
                parent_hash,
                number,
                extra_data: extra.into(),
                ..Default::default()
            };
            let hash = if number == 5 { HASH } else { B256::ZERO };
            Ok(Some((hash, header)))
        };
        let stored = Stored {
            tip: blocks.last().map_or(0, |(number, ..)| *number),
            canonical: &canonical,
            lowest: blocks.first().map_or(0, |(number, ..)| *number),
            anchor,
            commits: commits.to_vec(),
        };
        hold_against_chain(&RANGE, &stored, new)
    }

    #[test]
    fn the_start_head_is_held_against_the_store() {
        let chain = <[_]>::to_vec;
        let child = |view, qc| chain(&[(4, 8, None), (5, 9, None), (6, view, Some((HASH, qc)))]);
        // The child carries the CommitQC, or a file does, or the import names the head.
        assert_eq!(hold(&child(129, 9), None, &[], true), Ok(Head::Checked));
        let fork = chain(&[(6, 129, Some((B256::repeat_byte(3), 9)))]);
        assert!(hold(&fork, Some((6, B256::ZERO, 129)), &[], false).is_err());
        let tip = chain(&[(4, 8, None), (5, 9, None)]);
        assert_eq!(hold(&tip, None, &[(HASH, 9)], true), Ok(Head::Checked));
        // A persisted setting cannot override the head's own header on restart.
        for view in [RANGE.after + 1, RANGE.through + 1] {
            let late = chain(&[(5, view, None)]);
            assert!(hold(&late, None, &[], false).is_err());
            assert!(hold(&late, None, &[(HASH, 9)], true).is_err());
        }
        let pivot = chain(&[(4, 8, None)]);
        assert_eq!(
            hold(&pivot, Some((5, HASH, 9)), &[], true),
            Ok(Head::Checked)
        );
        // Another view, another hash, a void child, a void QC.
        assert!(hold(&child(129, 8), None, &[], true).is_err());
        assert!(hold(&tip, None, &[(HASH, 8)], true).is_err());
        assert!(hold(&pivot, Some((5, HASH, 8)), &[], true).is_err());
        assert!(hold(&pivot, Some((5, B256::ZERO, 9)), &[], true).is_err());
        assert!(hold(&child(128, 9), None, &[], true).is_err());
        assert!(hold(&child(129, 128), None, &[], true).is_err());
        // The head without its CommitQC: only with a kept value.
        assert!(hold(&tip, None, &[], true).is_err());
        assert_eq!(hold(&tip, None, &[], false), Ok(Head::NoCommit));
        // The store ends below, or begins above.
        assert_eq!(hold(&pivot, None, &[], true), Ok(Head::NotYet));
        let above = chain(&[(7, 129, None), (8, 130, None)]);
        let anchor = |view| Some((9, B256::ZERO, view));
        assert_eq!(hold(&above, anchor(131), &[], true), Ok(Head::Below));
        assert!(hold(&above, None, &[], true).is_err());
        let low = chain(&[(7, 128, None), (8, 130, None)]);
        assert!(hold(&low, anchor(131), &[], true).is_err());
        assert!(hold(&above, anchor(128), &[], true).is_err());
    }

    /// The header of the start head itself: a view above `L` says that `L` is too low, any
    /// other says nothing, and nor does another block.
    #[test]
    fn the_start_heads_header_refutes_a_low_view() {
        assert!(RANGE.refuted_by_header(RANGE.hash, RANGE.after + 1));
        assert!(RANGE.refuted_by_header(RANGE.hash, RANGE.through + 1));
        assert!(!RANGE.refuted_by_header(RANGE.hash, RANGE.after));
        assert!(!RANGE.refuted_by_header(RANGE.hash, RANGE.after - 1));
        assert!(!RANGE.refuted_by_header(B256::ZERO, RANGE.after + 1));
    }
}
