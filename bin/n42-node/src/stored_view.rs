//! The highest view stored by this node, for the operator vote floor of a
//! start without a vote record (devlog-294, V14-1 item 5).
//!
//! The execution layer keeps canonical headers only, and a sibling below the
//! head can name a higher view. So every durable place that holds a header, a
//! block or a certificate for a block counts:
//!
//! - the chain database: the tip's header;
//! - `native_headers.store` (Profile 1): all headers of the top
//!   [`HEADER_HEIGHTS`] heights, siblings included;
//! - `blocks.journal`: every journalled block, by its header and by the view it
//!   was journalled in;
//! - certificates: `consensus_state.json` (lock and last CommitQC),
//!   `locked_qc.bin`, `committed_head.bin`, and the QC (or the TC's high QC) of
//!   `view_entry.bin`. A QC's view is at or above its block's header view.
//!
//! Two records tell which views this member was in, and it may have voted there
//! ([`StoredViews::entered`]): the certificate in `view_entry.bin` (written before
//! the first signature in a view, view 1 included) and the last counted Timeout, in
//! `timeout_count.bin` and in the snapshot. A file of
//! the two that is there but does not read is a trace too ([`StoredViews::damaged`]).
//! So is one damaged slot of `view_entry.bin` beside a valid one: it may be the newer.
//!
//! The checkpoint (`cp1-anchor.json`, and the next block beside it, at or below its
//! `q`) has its own, stricter bound: `q + 2`, `check_cp1_vote_floor`.
//!
//! The snapshot's own view ([`StoredViews::snapshot`]) matters beside a vote log
//! that only carries the new-key marker: an old copy of it hides a vote in that view.
//! Beside a lost log Profile 1 refuses every floor before this check
//! (`refuse_floor_for_lost_vote_log`), and elsewhere the floor is raised to its view.

use alloy_consensus::Header;
use n42_chainspec::profile1::Profile1Header;
use n42_consensus::{EntryCertificate, Gov5NativeHeader};
use n42_consensus_service::block_journal::BlockJournal;
use n42_consensus_service::native_header_store::NativeHeaderStore;
use n42_consensus_service::persistence::{self, ConsensusSnapshot, StoredViews};
use n42_consensus_service::view_entry::{SlotState, load_view_entry};
use n42_network::gov5_header_view;
use reth_provider::{BlockNumReader, HeaderProvider};
use std::path::Path;

/// How many heights of `native_headers.store` are read (as gov5 does).
const HEADER_HEIGHTS: u64 = 1024;

/// The durable places beside the chain database.
pub struct StoredFiles<'a> {
    /// `locked_qc.bin`, `committed_head.bin` and `view_entry.bin` are beside it.
    pub vote_log_path: &'a Path,
    pub native_headers: Option<&'a NativeHeaderStore>,
    pub block_journal: Option<&'a BlockJournal>,
    pub snapshot: Option<&'a ConsensusSnapshot>,
}

/// Everything the operator floor is held against. `enter` is `enter()` under
/// the chain's leader schedule.
pub fn stored_views<P>(
    provider: &P,
    files: &StoredFiles<'_>,
    enter: impl Fn(&EntryCertificate) -> u64,
) -> Result<StoredViews, String>
where
    P: BlockNumReader + HeaderProvider<Header = Header>,
{
    let loaded = load_view_entry(files.vote_log_path);
    let damaged_entry = loaded.present
        && (loaded.best.is_none()
            || loaded
                .slots
                .iter()
                .any(|slot| matches!(slot, SlotState::Damaged(_))));
    let entry = loaded.certificate();
    let timed_out = persistence::load_timeout_count(files.vote_log_path);
    let stored = highest_stored_view(provider, files)?;
    Ok(StoredViews {
        block: stored.any,
        named: stored.named,
        entered: entry
            .as_ref()
            .map_or(0, enter)
            .max(timed_out.map_or(0, |(view, _)| view))
            .max(files.snapshot.map_or(0, |saved| saved.timeout_count_view)),
        damaged: damaged_entry || persistence::timeout_count_damaged(files.vote_log_path),
        snapshot: files.snapshot.map(|snapshot| snapshot.current_view),
    })
}

/// The view of the highest commit stored beside the vote log or in the snapshot; 0
/// when there is none. A marker that can't be read counts as none here: the start of
/// the committed head reports it.
pub(crate) fn stored_commit_view(
    vote_log_path: &Path,
    snapshot: Option<&ConsensusSnapshot>,
) -> u64 {
    let marker = persistence::load_committed_head(vote_log_path);
    let marker = marker.ok().flatten().map_or(0, |qc| qc.view);
    marker.max(snapshot.map_or(0, |saved| saved.last_committed_qc.view))
}

/// What [`StoredViews`] says about blocks and certificates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Stored {
    /// `StoredViews::block`.
    any: Option<u64>,
    /// `StoredViews::named`.
    named: u64,
}

/// The highest view stored anywhere, `None` when nothing above genesis is
/// stored. Header views are read from the extra data, never derived from the
/// number. A header that is missing, unreadable or carries no view is an error.
fn highest_stored_view<P>(provider: &P, files: &StoredFiles<'_>) -> Result<Stored, String>
where
    P: BlockNumReader + HeaderProvider<Header = Header>,
{
    let error = |error: reth_provider::ProviderError| error.to_string();
    // The block journal may have been replayed above the database's own tip.
    // Views rise along a chain, so the tip carries the highest canonical one.
    let tip = provider
        .last_block_number()
        .map_err(error)?
        .max(provider.best_block_number().map_err(error)?);
    let canonical = view_at_tip(tip, || provider.header_by_number(tip).map_err(error))?;
    let files = views_in_files(files)?;
    Ok(Stored {
        any: canonical.max(files.any),
        named: files.named.max(canonical.unwrap_or(0)),
    })
}

fn view_at_tip(
    tip: u64,
    header: impl FnOnce() -> Result<Option<Header>, String>,
) -> Result<Option<u64>, String> {
    if tip == 0 {
        return Ok(None);
    }
    let header = header()
        .map_err(|error| format!("header {tip} is unreadable: {error}"))?
        .ok_or_else(|| format!("header {tip} is missing"))?;
    header_view(&header).map(Some)
}

fn header_view(header: &Header) -> Result<u64, String> {
    gov5_header_view(header)
        .map_err(|error| format!("header {} carries no view: {error}", header.number))
}

/// The view of a stored native header, in the Profile-1 or the gov5 encoding.
fn native_view(rlp: &[u8]) -> Result<u64, String> {
    if let Ok(native) = Profile1Header::decode(rlp) {
        return header_view(&native.header);
    }
    let native = Gov5NativeHeader::decode(rlp)
        .map_err(|error| format!("a stored native header does not decode: {error}"))?;
    header_view(&native.header)
}

fn views_in_files(files: &StoredFiles<'_>) -> Result<Stored, String> {
    let mut views = Vec::new();
    // Views filed by a sender's word, where the header beside them says another.
    let mut claimed = Vec::new();
    if let Some(store) = files.native_headers {
        let headers = store
            .top_headers(HEADER_HEIGHTS)
            .map_err(|error| error.to_string())?;
        for (number, rlp) in headers {
            if number > 0 {
                views.push(native_view(&rlp)?);
            }
        }
    }
    if let Some(journal) = files.block_journal {
        let records = journal
            .records()
            .map_err(|error| format!("the block journal is unreadable: {error}"))?;
        for record in records {
            match record.native_header.as_deref() {
                Some(rlp) => {
                    claimed.push(record.view);
                    views.push(native_view(rlp)?);
                }
                None => views.push(record.view),
            }
        }
    }
    let lock = persistence::load_durable_lock(files.vote_log_path)
        .map_err(|error| format!("the durable lock is unreadable: {error}"))?;
    let committed =
        persistence::load_committed_head(files.vote_log_path).map_err(|error| error.to_string())?;
    let entry = match load_view_entry(files.vote_log_path).certificate() {
        Some(EntryCertificate::Qc(qc)) => Some(qc),
        Some(EntryCertificate::Tc(tc)) => Some(tc.high_qc),
        Some(EntryCertificate::Jc(_)) | None => None,
    };
    let snapshot = files
        .snapshot
        .into_iter()
        .flat_map(|snapshot| [snapshot.locked_qc.view, snapshot.last_committed_qc.view]);
    let certified = [lock, committed, entry]
        .into_iter()
        .flatten()
        .map(|qc| qc.view)
        .chain(snapshot);
    // The genesis QC (view 0) names no stored block.
    let certified = certified.filter(|view| *view > 0).max();
    let named = views
        .iter()
        .copied()
        .max()
        .max(certified.map(|view| view.saturating_add(1)));
    Ok(Stored {
        any: views.into_iter().chain(claimed).max().max(certified),
        named: named.unwrap_or(0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::B256;
    use n42_consensus::VoteLogWriter;
    use n42_consensus_service::persistence::{
        FileVoteLog, JournalState, VoteFloorPlan, check_cp1_vote_floor, check_stored_views,
        classify_journal, encode_committed_head,
    };
    use n42_primitives::consensus::{QuorumCertificate, TimeoutCertificate};

    fn highest_view_in_files(files: &StoredFiles<'_>) -> Result<Option<u64>, String> {
        views_in_files(files).map(|stored| stored.any)
    }

    fn header(number: u64, extra: Vec<u8>) -> Header {
        Header {
            number,
            extra_data: extra.into(),
            ..Default::default()
        }
    }

    fn qc(view: u64) -> QuorumCertificate {
        QuorumCertificate {
            view,
            block_hash: B256::repeat_byte(view as u8),
            ..QuorumCertificate::genesis()
        }
    }

    #[test]
    fn the_view_comes_from_the_extra_data_and_a_bad_tip_is_an_error() {
        assert_eq!(view_at_tip(0, || panic!("not read")), Ok(None));
        // View 40 at height 7: timeouts leave gaps.
        let h2 = header(7, n42_network::gov5_header_extra(40, &[]));
        assert_eq!(view_at_tip(7, || Ok(Some(h2))), Ok(Some(40)));
        for (stored, reason) in [
            (Ok(Some(header(7, Vec::new()))), "carries no view"),
            (Ok(Some(header(7, b"N42H\x01".to_vec()))), "carries no view"),
            (Ok(None), "is missing"),
            (Err("disk".to_owned()), "is unreadable: disk"),
        ] {
            let error = view_at_tip(7, || stored).unwrap_err();
            assert!(error.contains(&format!("header 7 {reason}")), "{error}");
        }
    }

    /// Every file counts by itself, and a sibling below the top counts too.
    #[test]
    fn every_durable_place_counts() {
        type Fill = fn(&Path);
        let native = |number: u64, view: u64| {
            let header = Profile1Header {
                header: Header {
                    base_fee_per_gas: Some(0),
                    withdrawals_root: Some(B256::ZERO),
                    blob_gas_used: Some(0),
                    excess_blob_gas: Some(0),
                    parent_beacon_block_root: Some(B256::ZERO),
                    requests_hash: Some(B256::ZERO),
                    block_access_list_hash: Some(B256::ZERO),
                    slot_number: Some(number),
                    ..header(number, n42_network::gov5_header_extra(view, &[]))
                },
                mobile_registry_root: B256::ZERO,
            };
            header.encode()
        };
        let places: [(&str, u64, Fill); 4] = [
            ("nothing", 0, |_| ()),
            ("locked_qc.bin", 21, |path| {
                let log = FileVoteLog::open(path.to_owned()).unwrap();
                log.record_lock_ext(&qc(21), None).unwrap();
            }),
            ("committed_head.bin", 22, |path| {
                let bytes = encode_committed_head(&qc(22)).unwrap();
                std::fs::write(persistence::committed_head_path(path), bytes).unwrap();
            }),
            ("view_entry.bin", 23, |path| {
                let tc = TimeoutCertificate {
                    view: 30,
                    aggregate_signature: qc(23).aggregate_signature,
                    signers: Default::default(),
                    high_qc: qc(23),
                };
                let log = FileVoteLog::open(path.to_owned()).unwrap();
                log.record_view_entry(&EntryCertificate::Tc(Box::new(tc)))
                    .unwrap();
            }),
        ];
        for (place, view, fill) in places {
            let dir = tempfile::tempdir().unwrap();
            let vote_log_path = dir.path().join("vote_log.bin");
            fill(&vote_log_path);
            let files = StoredFiles {
                vote_log_path: &vote_log_path,
                native_headers: None,
                block_journal: None,
                snapshot: None,
            };
            let expected = (view > 0).then_some(view);
            assert_eq!(highest_view_in_files(&files), Ok(expected), "{place}");
        }

        let dir = tempfile::tempdir().unwrap();
        let vote_log_path = dir.path().join("vote_log.bin");
        let (store, _) = NativeHeaderStore::open(dir.path().join("h.store")).unwrap();
        // Block 6 of view 50 lost against block 6 of view 45; the chain went on.
        for (number, view) in [(5, 44), (6, 50), (6, 45), (7, 46)] {
            store.append(number, &native(number, view)).unwrap();
        }
        let mut files = StoredFiles {
            vote_log_path: &vote_log_path,
            native_headers: Some(&store),
            block_journal: None,
            snapshot: None,
        };
        assert_eq!(highest_view_in_files(&files), Ok(Some(50)));
        store.append(8, b"no header").unwrap();
        assert!(highest_view_in_files(&files).is_err());

        let (journal, _) = BlockJournal::open(dir.path().join("blocks.journal")).unwrap();
        journal_block(&journal, 60);
        files.native_headers = None;
        files.block_journal = Some(&journal);
        assert_eq!(highest_view_in_files(&files), Ok(Some(60)));

        // Both certificates of the snapshot, each by itself.
        for (lock, commit, expected) in [(0, 0, None), (24, 0, Some(24)), (0, 25, Some(25))] {
            let snapshot = snapshot(lock, commit);
            let files = StoredFiles {
                vote_log_path: &vote_log_path,
                native_headers: None,
                block_journal: None,
                snapshot: Some(&snapshot),
            };
            assert_eq!(
                highest_view_in_files(&files),
                Ok(expected),
                "{lock}, {commit}"
            );
        }
    }

    /// The higher one of the two places counts, and a lock does not.
    #[test]
    fn the_highest_stored_commit_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        assert_eq!(stored_commit_view(&path, None), 0);
        assert_eq!(stored_commit_view(&path, Some(&snapshot(24, 20))), 20);
        let bytes = encode_committed_head(&qc(22)).unwrap();
        let marker = persistence::committed_head_path(&path);
        std::fs::write(&marker, bytes).unwrap();
        assert_eq!(stored_commit_view(&path, None), 22);
        assert_eq!(stored_commit_view(&path, Some(&snapshot(24, 20))), 22);
        assert_eq!(stored_commit_view(&path, Some(&snapshot(24, 23))), 23);
        std::fs::write(&marker, b"no marker").unwrap();
        assert_eq!(stored_commit_view(&path, Some(&snapshot(24, 20))), 20);
    }

    fn snapshot(lock: u64, commit: u64) -> ConsensusSnapshot {
        let certificate = |view| match view {
            0 => QuorumCertificate::genesis(),
            view => qc(view),
        };
        ConsensusSnapshot {
            version: 5,
            current_view: 30,
            locked_qc: certificate(lock),
            last_committed_qc: certificate(commit),
            consecutive_timeouts: 0,
            timeout_count_view: 0,
            scheduled_epoch_transition: None,
            authorized_verifiers: Vec::new(),
            committed_block_count: 0,
            last_voted_view: 0,
            last_commit_voted_view: 0,
            current_epoch_validators: None,
            execution_validated_head_view: 0,
            execution_validated_head_hash: B256::ZERO,
        }
    }

    /// The vote log and the snapshot are lost, `view_entry.bin` still holds
    /// TC(9), which enters 16 at tenure 8: the key may have voted there.
    #[test]
    fn the_entry_record_bounds_a_floor_from_below() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let tc = TimeoutCertificate {
            view: 9,
            aggregate_signature: qc(9).aggregate_signature,
            signers: Default::default(),
            high_qc: QuorumCertificate::genesis(),
        };
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_view_entry(&EntryCertificate::Tc(Box::new(tc)))
            .unwrap();
        log.record_vote(16).unwrap();
        drop(log);
        std::fs::remove_file(&path).unwrap();

        let schedule = n42_consensus::LeaderSchedule {
            tenure: 8,
            rotate_on_timeout_from: Some(0),
        };
        let provider = reth_provider::noop::NoopProvider::default();
        let start = |floor| {
            let files = StoredFiles {
                vote_log_path: &path,
                native_headers: None,
                block_journal: None,
                snapshot: None,
            };
            let journal = classify_journal(&path).unwrap();
            check_stored_views(&path, journal, Some(floor), true, || {
                stored_views(&provider, &files, |cert| match cert {
                    EntryCertificate::Tc(tc) => schedule.view_after_tc(tc.view, 0),
                    other => panic!("{other:?}"),
                })
            })
        };
        for floor in [0, 12, 16] {
            let error = start(floor).unwrap_err().to_string();
            assert!(error.contains("least accepted floor is 17"), "{error}");
        }
        start(17).unwrap();

        // After an abstaining start the same.
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_vote_floor(n42_consensus::VOTE_FLOOR_UNKNOWN)
            .unwrap();
        assert!(start(0).is_err());
        assert!(start(16).is_err());
        start(17).unwrap();
        // A Timeout in a later view, entered without a certificate.
        log.record_timeout_count(20, 1).unwrap();
        assert!(start(20).is_err());
        start(21).unwrap();
    }

    /// The vote floor part of a Profile-1 start, in the order of `main.rs`, up to
    /// the plan that is journalled. The chain database is empty; `q` is the
    /// checkpoint's highest certificate view.
    fn node_start(
        path: &Path,
        floor: Option<u64>,
        snapshot: Option<&ConsensusSnapshot>,
        q: Option<u64>,
    ) -> Result<VoteFloorPlan, String> {
        let text = |error: std::io::Error| error.to_string();
        let journal = classify_journal(path).map_err(text)?;
        let journal = persistence::journal_beside_snapshot(journal, snapshot);
        persistence::refuse_floor_for_lost_vote_log(path, floor, snapshot).map_err(text)?;
        if let Some(floor) = floor {
            check_cp1_vote_floor(VoteFloorPlan::Floor(floor), journal, q)?;
        }
        persistence::begin_vote_floor_request(path, journal, floor).map_err(text)?;
        let schedule = n42_consensus::LeaderSchedule {
            tenure: 8,
            rotate_on_timeout_from: Some(0),
        };
        let files = StoredFiles {
            vote_log_path: path,
            native_headers: None,
            block_journal: None,
            snapshot,
        };
        let provider = reth_provider::noop::NoopProvider::default();
        let checked = check_stored_views(path, journal, floor, true, || {
            stored_views(&provider, &files, |cert| match cert {
                EntryCertificate::Tc(tc) => schedule.view_after_tc(tc.view, 0),
                EntryCertificate::Qc(qc) => qc.view + 1,
                EntryCertificate::Jc(jc) => jc.enter(),
            })
        })
        .map_err(text)?;
        let plan = checked.hold(persistence::plan_vote_floor(checked.journal, floor, true));
        let view = snapshot.map(|snapshot| snapshot.current_view);
        let plan = persistence::raise_floor_to_snapshot(plan, checked.journal, view);
        check_cp1_vote_floor(plan, checked.journal, q)?;
        Ok(plan)
    }

    /// The vote log of a member started with floor 0 that signed nothing yet.
    fn marked_log(dir: &tempfile::TempDir) -> std::path::PathBuf {
        let path = dir.path().join("vote_log.bin");
        drop(FileVoteLog::open(path.clone()).unwrap());
        persistence::record_new_key(&path).unwrap();
        path
    }

    fn snapshot_in(view: u64, lock: u64) -> ConsensusSnapshot {
        ConsensusSnapshot {
            current_view: view,
            ..snapshot(lock, 0)
        }
    }

    fn enter_by(path: &Path, cert: EntryCertificate) {
        let log = FileVoteLog::open(path.to_owned()).unwrap();
        log.record_view_entry(&cert).unwrap();
    }

    /// The key voted in view 16 and an old copy of its marked log came back. The
    /// entry record is lost or old; the snapshot, saved on entering 16, shows it.
    #[test]
    fn a_marked_log_beside_a_snapshot_holds_votes_through_its_view() {
        for old_entry in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = marked_log(&dir);
            if old_entry {
                enter_by(&path, EntryCertificate::Qc(qc(8)));
            }
            let snapshot = snapshot_in(16, 0);
            let start = |floor| node_start(&path, floor, Some(&snapshot), None);
            // QC(8) names a stored block: no record at all. Else held through 16.
            let expected = match old_entry {
                true => VoteFloorPlan::Abstain,
                false => VoteFloorPlan::Floor(16),
            };
            assert_eq!(start(None), Ok(expected));
            if old_entry {
                for floor in [0, 9, 1_000] {
                    let error = start(Some(floor)).unwrap_err();
                    assert!(error.contains("new data directory"), "{error}");
                }
            } else {
                assert_eq!(start(Some(0)), Ok(VoteFloorPlan::Floor(16)));
            }
        }
        // TC(1) enters 8, the snapshot says 16.
        let dir = tempfile::tempdir().unwrap();
        let path = marked_log(&dir);
        enter_by(&path, EntryCertificate::Tc(Box::new(tc(1))));
        let snapshot = snapshot_in(16, 0);
        for floor in [None, Some(0)] {
            let plan = node_start(&path, floor, Some(&snapshot), None);
            assert_eq!(plan, Ok(VoteFloorPlan::Floor(16)));
        }
    }

    /// Members of a new chain stopped cleanly before anything was signed, and
    /// started again by the same script: the snapshot alone refuses nothing.
    #[test]
    fn a_new_chain_restarted_with_its_first_script_starts() {
        let dir = tempfile::tempdir().unwrap();
        let path = marked_log(&dir);
        let snapshot = snapshot_in(1, 0);
        let start = |floor| node_start(&path, floor, Some(&snapshot), None);
        assert_eq!(start(Some(0)), Ok(VoteFloorPlan::Floor(0)));
        assert_eq!(start(None), Ok(VoteFloorPlan::None));
    }

    /// A marked log copied into a datadir made from a checkpoint is no record:
    /// the checkpoint's bound holds.
    #[test]
    fn a_marked_log_does_not_lift_the_checkpoint_bound() {
        let dir = tempfile::tempdir().unwrap();
        let path = marked_log(&dir);
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_lock_ext(&qc(40), None).unwrap();
        drop(log);
        let start = |floor| node_start(&path, floor, None, Some(40));
        let error = start(Some(41)).unwrap_err();
        assert!(error.contains("below q + 2 = 42"), "{error}");
        assert_eq!(start(Some(42)), Ok(VoteFloorPlan::Floor(42)));
        persistence::finish_vote_floor_request(&path).unwrap();
        assert_eq!(start(None), Ok(VoteFloorPlan::Abstain));
    }

    /// An entry record is written just before the first signature, in view 1 at the
    /// earliest. A file without a valid slot says so much, and refuses floor 0.
    #[test]
    fn a_damaged_entry_record_is_a_trace() {
        let good = |seq| {
            let cert = EntryCertificate::Tc(Box::new(tc(1)));
            n42_consensus_service::view_entry::encode_slot(seq, &cert).unwrap()
        };
        let mut torn = good(1);
        torn.truncate(60);
        let mut newer_damaged = good(1);
        newer_damaged.resize(n42_consensus_service::view_entry::SLOT_SIZE, 0);
        newer_damaged.extend_from_slice(&good(2)[..60]);
        // The older slot is valid and enters 8.
        for (bytes, least) in [(Vec::new(), 2), (torn, 2), (newer_damaged, 9)] {
            for marked in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("vote_log.bin");
                if marked {
                    marked_log(&dir);
                }
                let entry = n42_consensus_service::view_entry::view_entry_path(&path);
                std::fs::write(entry, &bytes).unwrap();
                let start = |floor| node_start(&path, floor, None, None);
                for floor in [0, least - 1] {
                    let error = start(Some(floor)).unwrap_err();
                    let least = format!("least accepted floor is {least}");
                    assert!(error.contains(&least), "{error}");
                }
                assert_eq!(start(Some(least)), Ok(VoteFloorPlan::Floor(least)));
                let _ = persistence::finish_vote_floor_request(&path);
                assert_eq!(start(None), Ok(VoteFloorPlan::Abstain));
            }
        }
    }

    /// The key voted, or timed out, in view 1 and lost only its vote log. Without a
    /// snapshot a floor from 2 up starts it; beside one, view 1 included, none does.
    #[test]
    fn a_signature_in_view_1_is_a_trace() {
        for timed_out in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = marked_log(&dir);
            enter_by(&path, EntryCertificate::Qc(QuorumCertificate::genesis()));
            let log = FileVoteLog::open(path.clone()).unwrap();
            if timed_out {
                log.record_timeout_count(1, 1).unwrap();
                log.record_timeout(1).unwrap();
            } else {
                log.record_vote(1).unwrap();
            }
            drop(log);
            std::fs::remove_file(&path).unwrap();
            for floor in [0, 1] {
                let error = node_start(&path, Some(floor), None, None).unwrap_err();
                assert!(error.contains("least accepted floor is 2"), "{error}");
            }
            for floor in [2, 9] {
                let plan = node_start(&path, Some(floor), None, None);
                assert_eq!(plan, Ok(VoteFloorPlan::Floor(floor)));
                persistence::finish_vote_floor_request(&path).unwrap();
            }
            let snapshot = snapshot_in(1, 0);
            for floor in [0, 2, 9] {
                let error = node_start(&path, Some(floor), Some(&snapshot), None).unwrap_err();
                assert!(
                    error.contains("No floor is accepted in this data directory"),
                    "{error}"
                );
            }
            let plan = node_start(&path, None, Some(&snapshot), None);
            assert_eq!(plan, Ok(VoteFloorPlan::Abstain));
        }
    }

    /// What the refusal beside a snapshot says about a floor of an earlier start that
    /// was never journalled: with its request moved away the start abstains.
    #[test]
    fn beside_a_snapshot_a_left_floor_request_is_moved_away() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let missing = classify_journal(&path).unwrap();
        persistence::begin_vote_floor_request(&path, missing, Some(20)).unwrap();
        let snapshot = snapshot_in(16, 0);
        let request = persistence::vote_floor_request_path(&path);
        let error = node_start(&path, Some(20), Some(&snapshot), None).unwrap_err();
        let advice = format!("If {} is there, move it away first", request.display());
        assert!(error.contains(&advice), "{error}");
        assert!(node_start(&path, None, Some(&snapshot), None).is_err());
        std::fs::rename(&request, dir.path().join("aside")).unwrap();
        let plan = node_start(&path, None, Some(&snapshot), None);
        assert_eq!(plan, Ok(VoteFloorPlan::Abstain));
    }

    /// A new chain that only waited: every view change saved a snapshot, so no
    /// floor is accepted, a common one neither. New data directories with one common floor start it.
    #[test]
    fn members_that_waited_need_new_data_directories() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        enter_by(&path, EntryCertificate::Tc(Box::new(tc(9))));
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_vote_floor(n42_consensus::VOTE_FLOOR_UNKNOWN)
            .unwrap();
        let snapshot = snapshot_in(16, 0);
        for floor in [0, 17, 1_000] {
            let error = node_start(&path, Some(floor), Some(&snapshot), None).unwrap_err();
            assert!(
                error.contains("every member can take a new data directory"),
                "{error}"
            );
        }
        let plan = node_start(&path, None, Some(&snapshot), None);
        assert_eq!(plan, Ok(VoteFloorPlan::Abstain));
        let new = tempfile::tempdir().unwrap().path().join("vote_log.bin");
        let plan = node_start(&new, Some(17), None, None);
        assert_eq!(plan, Ok(VoteFloorPlan::Floor(17)));
    }

    fn tc(view: u64) -> TimeoutCertificate {
        TimeoutCertificate {
            view,
            aggregate_signature: qc(view).aggregate_signature,
            signers: Default::default(),
            high_qc: QuorumCertificate::genesis(),
        }
    }

    /// A block of `view` on genesis, made durable as an R2 vote does it.
    fn journal_block(journal: &BlockJournal, view: u64) {
        let header = header(1, n42_network::gov5_header_extra(view, &[]));
        let hash = header.hash_slow();
        journal_block_as(journal, header, hash, view);
    }

    /// Journals a block of `header`, filed under `view`.
    fn journal_block_as(journal: &BlockJournal, header: Header, hash: B256, view: u64) {
        use alloy_rpc_types_engine::{ExecutionData, ExecutionPayload, ExecutionPayloadSidecar};
        let block = alloy_consensus::Block::<alloy_consensus::TxEnvelope>::uncle(header);
        let (payload, _) = ExecutionPayload::from_block_unchecked(hash, &block);
        let data = ExecutionData::new(payload, ExecutionPayloadSidecar::none());
        let genesis = block.header.parent_hash;
        journal.set_persisted_chain(std::sync::Arc::new(
            n42_consensus_service::block_journal::FnPersistedChain::new(
                || Some(0),
                move |number: u64| (number == 0).then_some(genesis),
            ),
        ));
        journal.stage_execution(hash, view, 1, &data);
        journal.ensure_durable(hash).unwrap();
        assert!(journal.is_durable(&hash));
    }

    /// The cases of `lost-records-late-floor-4.json` with an operator's floor and
    /// blocks on the disk: a floor at or below the view of a stored block is
    /// refused, and a block that was refused leaves no trace for the check.
    #[test]
    fn an_operator_floor_against_the_stored_blocks_of_the_late_floor_vectors() {
        let file: serde_json::Value = serde_json::from_str(include_str!(
            "../../../crates/n42-network/tests/fixtures/v14-lost-records/lost-records-late-floor-4.json"
        ))
        .unwrap();
        assert_eq!(file["schema"], "n42-v14-lost-records-late-floor-4");
        let steps = |name: &str| {
            let vectors = file["vectors"].as_array().unwrap().iter();
            let mut found = vectors.filter(|vector| vector["name"] == name);
            found.next().unwrap()["steps"].as_array().unwrap().clone()
        };
        let provider = reth_provider::noop::NoopProvider::default();
        // A start with `floor` on the blocks of `views`, after the certificate for `certified`.
        let start = |views: &[u64], certified: Option<u64>, floor: u64| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("vote_log.bin");
            let log = FileVoteLog::open(path.clone()).unwrap();
            log.record_vote_floor(n42_consensus::VOTE_FLOOR_UNKNOWN)
                .unwrap();
            if let Some(view) = certified {
                enter_by(&path, EntryCertificate::Qc(qc(view)));
            }
            let (blocks, _) = BlockJournal::open(dir.path().join("blocks.journal")).unwrap();
            for view in views {
                journal_block(&blocks, *view);
            }
            let files = StoredFiles {
                vote_log_path: &path,
                native_headers: None,
                block_journal: Some(&blocks),
                snapshot: None,
            };
            let journal = classify_journal(&path).unwrap();
            check_stored_views(&path, journal, Some(floor), true, || {
                stored_views(&provider, &files, |cert| match cert {
                    EntryCertificate::Qc(qc) => qc.view + 1,
                    other => panic!("{other:?}"),
                })
            })
            .map(|checked| persistence::plan_vote_floor(checked.journal, Some(floor), true))
            .map_err(|error| error.to_string())
        };

        let on_disk = steps("a_floor_that_a_block_on_the_disk_contradicts");
        let view = on_disk[1]["disk_has_block_of_view"].as_u64().unwrap();
        let floors = on_disk[2]["floors"].as_array().unwrap();
        assert_eq!(floors.len(), 3);
        for case in floors {
            let floor = case["operator_floor"].as_u64().unwrap();
            assert_eq!(case["may_be_refused"], true);
            let error = start(&[view], None, floor).unwrap_err();
            let least = format!("least accepted floor is {}", view + 1);
            assert!(error.contains(&least), "{floor}: {error}");
        }
        let above = start(&[view], None, view + 1);
        assert_eq!(above, Ok(VoteFloorPlan::Floor(view + 1)));

        let pulled = steps("a_child_without_a_view_lifts_no_bound");
        let certified = pulled[1]["view"].as_u64();
        let pulls = pulled[2]["pulls"].as_array().unwrap();
        assert_eq!(pulls.len(), 4);
        let floor = pulled[3]["operator_floor"].as_u64().unwrap();
        for pull in pulls {
            let parent = pull["view_of_R"].as_u64().unwrap();
            let mut views: Vec<u64> = pull["view_of_Q"].as_u64().into_iter().collect();
            if pull["stores_R"] == true {
                views.push(parent);
            }
            let plan = start(&views, certified, floor);
            assert_eq!(plan, Ok(VoteFloorPlan::Floor(floor)), "{pull}");
            assert!(floor < pulled[3]["floor_below"].as_u64().unwrap());
            views.push(parent);
            assert_eq!(start(&views, certified, floor).is_ok(), parent < floor);
        }
    }

    /// What a floor from view reports must cover: a certificate counts for the view
    /// it leads to, a journal record for the view in its header and not for the one
    /// it was filed under.
    #[test]
    fn a_reports_floor_rests_on_headers_and_certificates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_lock_ext(&qc(21), None).unwrap();
        let (journal, _) = BlockJournal::open(dir.path().join("blocks.journal")).unwrap();
        let mut files = StoredFiles {
            vote_log_path: &path,
            native_headers: None,
            block_journal: None,
            snapshot: None,
        };
        let stored = views_in_files(&files).unwrap();
        assert_eq!((stored.any, stored.named), (Some(21), 22));

        let native = Gov5NativeHeader {
            header: header(1, n42_network::gov5_header_extra(40, &[])),
            mobile_registry_root: None,
        };
        let hash = n42_consensus::remember_gov5_native_header(&native.encode());
        journal_block_as(&journal, native.header, hash, u64::MAX);
        files.block_journal = Some(&journal);
        let stored = views_in_files(&files).unwrap();
        assert_eq!((stored.any, stored.named), (Some(u64::MAX), 40));
    }

    /// The record is lost, the node starts once without a floor (that leaves
    /// an abstention in the new log), then the old script starts it with 0.
    #[test]
    fn an_abstention_is_no_vote_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_vote_floor(n42_consensus::VOTE_FLOOR_UNKNOWN)
            .unwrap();
        log.record_timeout(41).unwrap();
        let journal = classify_journal(&path).unwrap();
        assert!(matches!(journal, JournalState::Present(_)));
        let check = |floor| {
            check_stored_views(&path, journal, Some(floor), true, || {
                Ok(StoredViews {
                    block: Some(40),
                    entered: 0,
                    ..Default::default()
                })
            })
        };
        assert!(check(0).is_err());
        check(41).unwrap();
    }
}
