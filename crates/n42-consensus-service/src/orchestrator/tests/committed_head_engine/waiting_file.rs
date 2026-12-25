//! The file of the commits that wait for their place, and the committed head's marker
//! where there was none: what a start knows after a higher commit took the lock file.

use super::evidence::{marker_on_disk, vote_for};
use super::restored_lock::{ErrorLines, start, start_with, wrongly_signed};
use super::*;
use crate::waiting_commits::{
    WAITING_COMMITS_KEPT, load_waiting_commits, waiting_commits_path, write_waiting_commits,
};

pub(super) fn on_disk(dir: &std::path::Path) -> Vec<(u64, B256)> {
    let commits = load_waiting_commits(&waiting_commits_path(&dir.join("vote_log.bin"))).unwrap();
    (commits.iter().map(|qc| (qc.view, qc.block_hash))).collect()
}

/// Block 45 is the committed head of view 60. K, of view 61 and without a header, waits;
/// then a commit of view 62 for block 47, whose header is away too, takes the lock file. K is
/// block 46 or a sibling of it. After a start the headers show the fork, or place both; a
/// start without the file does not know K.
#[test]
fn a_waiting_commit_that_lost_the_lock_file_is_known_after_a_start() {
    for (sibling, file) in [(true, true), (true, false), (false, true)] {
        let at = format!("{sibling} {file}");
        let (store, main, _) = chain_with_a_fork();
        let k = if sibling {
            put(&store, main[45], 46, 9)
        } else {
            main[46]
        };
        let away = [k, main[47]].map(|hash| (hash, store.lock().unwrap().remove(&hash).unwrap()));
        let dir = tempfile::tempdir().unwrap();
        let (mut orch, _lanes) = start(dir.path(), 59, &store);
        orch.engine.on_timeout().unwrap();
        commit(&mut orch.engine, 60, main[45]);
        assert_eq!(on_disk(dir.path()), vec![], "{at}");
        commit(&mut orch.engine, 61, k);
        assert_eq!(on_disk(dir.path()), vec![(60, main[45]), (61, k)], "{at}");
        commit(&mut orch.engine, 62, main[47]);
        let waiting = vec![(60, main[45]), (61, k), (62, main[47])];
        assert_eq!(on_disk(dir.path()), waiting, "{at}");
        assert_eq!(lock_on_disk(dir.path()), Some((62, main[47])), "{at}");
        drop(orch);
        if !file {
            std::fs::remove_file(dir.path().join("waiting_commits.bin")).unwrap();
        }

        let (mut orch, _lanes) = start(dir.path(), 63, &store);
        orch.enter_start_view();
        let resolver = orch.engine.committed_head_resolver();
        assert_eq!(resolver.pending_commits(), 1 + usize::from(file), "{at}");
        assert_eq!(resolver.committed_view(), Some(60), "{at}");
        assert_eq!(vote_for(&mut orch, main[48], main[47]), vec![], "{at}");
        let before = on_disk(dir.path());
        store.lock().unwrap().extend(away);
        orch.engine.recheck_committed_head().unwrap();
        let found = sibling && file;
        assert_eq!(orch.engine.committed_head_diverged(), found, "{at}");
        if found {
            assert_eq!(marker_on_disk(dir.path()), main[45], "{at}");
            assert_eq!(on_disk(dir.path()), before, "{at}");
        } else {
            assert_eq!(marker_on_disk(dir.path()), main[47], "{at}");
            assert_eq!(on_disk(dir.path()), vec![], "{at}");
        }
    }
}

/// The file cannot be read, or a certificate in it does not verify: the start goes on, an
/// ERROR line tells of the first, and votes go. An unread file is never overwritten: it
/// stays until a commit waits, and is moved aside then. While that fails nothing is written.
#[test]
fn a_file_that_says_nothing_holds_no_vote() {
    for damaged in [true, false] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let (mut orch, _lanes) = start(dir.path(), 59, &store);
        orch.engine.on_timeout().unwrap();
        commit(&mut orch.engine, 60, main[45]);
        let path = waiting_commits_path(&dir.path().join("vote_log.bin"));
        assert!(!path.exists(), "nothing has waited");
        let wrong = wrongly_signed(&orch.engine, 61, B256::repeat_byte(0x71));
        write_waiting_commits(&path, &[wrong]).unwrap();
        drop(orch);
        if damaged {
            let mut bytes = std::fs::read(&path).unwrap();
            *bytes.last_mut().unwrap() ^= 1;
            std::fs::write(&path, bytes).unwrap();
        }
        let before = std::fs::read(&path).unwrap();
        let line = "(waiting_commits.bin) cannot be read";
        let ((mut orch, _lanes), told) = ErrorLines::count(line, || start(dir.path(), 61, &store));
        assert_eq!(told, usize::from(damaged));
        let resolver = orch.engine.committed_head_resolver();
        assert_eq!(resolver.pending_commits(), 0);
        let voted = vote_for(&mut orch, main[46], main[45]);
        let blocks: Vec<_> = voted.iter().map(|(_, block)| *block).collect();
        assert_eq!(blocks, vec![main[46]], "{damaged}");
        orch.engine.recheck_committed_head().unwrap();
        if !damaged {
            assert_eq!(on_disk(dir.path()), vec![]);
            continue;
        }
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let k = B256::repeat_byte(0x72);
        let commit = qc(&orch.engine, 90, k, true);
        orch.engine.offer_commit(&commit);
        assert_eq!(on_disk(dir.path()), vec![(60, main[45]), (90, k)]);
        let aside = dir.path().join("waiting_commits.bin.unread");
        assert_eq!(std::fs::read(&aside).unwrap(), before);

        // It cannot be moved: every name is taken.
        std::fs::write(&path, &before).unwrap();
        for n in 1..100 {
            std::fs::write(
                dir.path().join(format!("waiting_commits.bin.unread.{n}")),
                b"",
            )
            .unwrap();
        }
        let (mut orch, _lanes) = start(dir.path(), 91, &store);
        let k = qc(&orch.engine, 95, B256::repeat_byte(0x73), true);
        orch.engine.offer_commit(&k);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(std::fs::read(&aside).unwrap(), before);
    }
}

/// A commit in the file with its header here, and no other source: it is not the committed
/// head from the start on, but is placed as any waiting commit, and then the marker.
#[test]
fn a_commit_from_the_file_is_placed_before_it_is_the_committed_head() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    let inputs = SeedInputs {
        waiting: vec![qc(&probe, 60, main[45], true)],
        chain_has_blocks: true,
        ..Default::default()
    };
    let seed = seed_marker(&inputs, &links_of(&store), identity(), &vset());
    assert_eq!(seed.marker, Marker::Unavailable);
    assert_eq!(seed.others.len(), 1);

    let path = waiting_commits_path(&dir.path().join("vote_log.bin"));
    write_waiting_commits(&path, &inputs.waiting).unwrap();
    let (mut orch, _lanes) = start(dir.path(), 61, &store);
    orch.engine.recheck_committed_head().unwrap();
    assert_eq!(marker_on_disk(dir.path()), main[45]);
    assert_eq!(on_disk(dir.path()), vec![]);
}

/// A commit from the file without a header bounds what the start takes as the committed
/// head, and one that another source has too is handed on once.
#[test]
fn a_commit_from_the_file_without_a_header_is_compared_first() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    let k = qc(&probe, 61, B256::repeat_byte(0x71), true);
    let lock = qc(&probe, 62, main[47], true);
    for file in [true, false] {
        let inputs = SeedInputs {
            marker: Some(Ok(qc(&probe, 60, main[45], true))),
            lock: Some(lock.clone()),
            waiting: if file {
                vec![k.clone(), lock.clone()]
            } else {
                Vec::new()
            },
            chain_has_blocks: true,
            ..Default::default()
        };
        let seed = seed_marker(&inputs, &links_of(&store), identity(), &vset());
        let (view, hash) = if file { (60, main[45]) } else { (62, main[47]) };
        assert_eq!(seed.marker, Marker::Committed { hash, view });
        let of_lock = seed.others.iter().filter(|(_, qc)| qc.view == 62).count();
        assert_eq!(of_lock, usize::from(file));
    }
}

/// A file with more certificates than one is written with is not read.
#[test]
fn a_file_with_too_many_certificates_is_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("waiting_commits.bin");
    for (count, read) in [
        (WAITING_COMMITS_KEPT, true),
        (WAITING_COMMITS_KEPT + 1, false),
    ] {
        write_waiting_commits(&path, &vec![QuorumCertificate::genesis(); count]).unwrap();
        assert_eq!(load_waiting_commits(&path).is_ok(), read, "{count}");
    }
}

/// A committed head and a known commit above it, both as given.
#[derive(Debug)]
struct Given(Mutex<[QuorumCertificate; 2]>);

impl CommittedHeadResolver for Given {
    fn verdict(&self, _: B256, _: Option<B256>) -> n42_consensus::committed_head::Verdict {
        n42_consensus::committed_head::Verdict::Allow
    }
    fn child_verdict(&self, _: B256) -> n42_consensus::committed_head::Verdict {
        n42_consensus::committed_head::Verdict::Allow
    }
    fn committed_qc(&self) -> Option<QuorumCertificate> {
        Some(self.0.lock().unwrap()[0].clone())
    }
    fn known_commit(&self) -> Option<QuorumCertificate> {
        Some(self.0.lock().unwrap()[1].clone())
    }
}

/// The marker was seen for one committed head: a higher one is looked at again.
#[test]
fn the_marker_is_looked_at_again_for_a_higher_committed_head() {
    let dir = tempfile::tempdir().unwrap();
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    let block = |view: u64| B256::repeat_byte(view as u8);
    let both = |view: u64| [view, view + 1].map(|view| qc(&probe, view, block(view), true));
    let given = Arc::new(Given(Mutex::new(both(60))));
    let (mut engine, _rx) = engine_at(80, dir.path().join("vote_log.bin"), given.clone());
    for view in [60, 62] {
        *given.0.lock().unwrap() = both(view);
        engine.recheck_committed_head().unwrap();
        assert_eq!(marker_on_disk(dir.path()), block(view));
        assert_eq!(lock_on_disk(dir.path()), Some((view + 1, block(view + 1))));
    }
}

/// The file cannot be written: an ERROR line, and the lock file takes the commit all the
/// same.
#[test]
fn a_file_that_cannot_be_written_holds_nothing_back() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let (mut orch, _lanes) = start(dir.path(), 59, &store);
    orch.engine.on_timeout().unwrap();
    commit(&mut orch.engine, 60, main[45]);
    std::fs::create_dir(dir.path().join("waiting_commits.bin.tmp")).unwrap();
    let k = B256::repeat_byte(0x71);
    let line = "could not write the file of the waiting commits (waiting_commits.bin)";
    let ((), told) = ErrorLines::count(line, || commit(&mut orch.engine, 61, k));
    assert_eq!(told, 1);
    assert_eq!(lock_on_disk(dir.path()), Some((61, k)));
}

/// There is no marker file, and the committed head S comes from the snapshot. A commit K on
/// another chain and without a header comes, before a stop or when it is the lock already: S is
/// the marker before the lock file and the snapshot name K. A start that knows K from both
/// finds the fork by the marker alone. While the marker cannot be written the lock file stays
/// and no vote goes.
#[test]
fn the_committed_head_is_the_marker_before_the_lock_file_takes_another_commit() {
    for (locked, writable) in [(false, true), (true, true), (false, false)] {
        let at = format!("{locked} {writable}");
        let (store, main, _) = chain_with_a_fork();
        let known = put(&store, main[44], 45, 9);
        let raw = store.lock().unwrap().remove(&known).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("vote_log.bin");
        let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
        let s = qc(&probe, 60, main[45], true);
        let k = qc(&probe, 61, known, true);
        if locked {
            let writer = FileVoteLog::open(log.clone()).unwrap();
            n42_consensus::VoteLogWriter::record_lock_ext(&writer, &k, None).unwrap();
            crate::persistence::record_journal_open(&log).unwrap();
        }
        let blocker = dir.path().join("committed_head.bin.tmp");
        if !writable {
            std::fs::create_dir(&blocker).unwrap();
        }
        let (mut orch, _lanes) = start_with(dir.path(), 61, s, || links_of(&store));
        crate::persistence::record_journal_open(&log).unwrap();
        let line = "could not write the marker of the committed head";
        let ((), told) = ErrorLines::count(line, || {
            commit(&mut orch.engine, 61, known);
            orch.engine.recheck_committed_head().unwrap();
        });
        assert_eq!(told, usize::from(!writable), "{at}");
        if !writable {
            assert_ne!(lock_on_disk(dir.path()), Some((61, known)), "{at}");
            assert_eq!(vote_for(&mut orch, main[46], main[45]), vec![], "{at}");
            std::fs::remove_dir(&blocker).unwrap();
            orch.engine.recheck_committed_head().unwrap();
        }
        assert_eq!(marker_on_disk(dir.path()), main[45], "{at}");
        assert_eq!(lock_on_disk(dir.path()), Some((61, known)), "{at}");
        assert!(!orch.engine.committed_head_diverged(), "{at}");
        drop(orch);

        // The marker alone, without the file of the waiting commits.
        std::fs::remove_file(dir.path().join("waiting_commits.bin")).unwrap();
        let (mut orch, _lanes) = start_with(dir.path(), 62, k, || links_of(&store));
        orch.enter_start_view();
        assert!(!orch.engine.committed_head_diverged(), "{at}");
        store.lock().unwrap().insert(known, raw);
        orch.engine.recheck_committed_head().unwrap();
        assert!(orch.engine.committed_head_diverged(), "{at}");
    }
}

/// Stopped between the lock and the marker: the marker is M of view 60, the lock the commit
/// C of view 70. The start takes C. A Round-1 lock of a later view then takes the lock file,
/// with nothing waiting: C is the marker before, and the next start still has it. A marker
/// that cannot be read stays as it is.
#[test]
fn a_marker_below_the_committed_head_is_moved_before_a_later_lock() {
    use n42_consensus::VoteLogWriter;
    for readable in [true, false] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("vote_log.bin");
        let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
        let writer = FileVoteLog::open(log.clone()).unwrap();
        let m = qc(&probe, 60, main[45], true);
        writer.record_committed_head(&m).unwrap();
        // A log with a record: a lock beside an empty one is refused.
        writer.record_vote(70).unwrap();
        let c = qc(&probe, 70, main[46], true);
        writer.record_lock_ext(&c, None).unwrap();
        drop(writer);

        let (mut orch, _lanes) = start(dir.path(), 71, &store);
        let resolver = orch.engine.committed_head_resolver();
        assert_eq!(resolver.committed_view(), Some(70));
        assert_eq!(marker_on_disk(dir.path()), main[45]);
        let marker = dir.path().join("committed_head.bin");
        if !readable {
            std::fs::write(&marker, b"unreadable").unwrap();
        }
        let voted = vote_for(&mut orch, main[47], main[46]);
        let [(view, block)] = voted[..] else {
            panic!("{voted:?}");
        };
        assert_eq!(block, main[47]);
        sources::certify(&mut orch.engine, view, main[47]);
        assert_eq!(sources::commit_votes(&mut orch.output_rx), vec![view]);
        assert_eq!(lock_on_disk(dir.path()), Some((view, main[47])));
        assert_eq!(orch.engine.committed_head_resolver().pending_commits(), 0);
        if !readable {
            assert_eq!(std::fs::read(&marker).unwrap(), b"unreadable");
            continue;
        }
        assert_eq!(marker_on_disk(dir.path()), main[46]);
        drop(orch);
        let (orch, _lanes) = start(dir.path(), view + 1, &store);
        let resolver = orch.engine.committed_head_resolver();
        assert_eq!(resolver.committed_view(), Some(70));
    }
}

/// The start could not read the file, but it can be read when the next commit waits: what
/// it holds waits too, nothing is moved aside, and K's header shows the fork. A certificate
/// that does not verify is left out.
#[test]
fn an_unread_file_is_read_once_more_before_it_is_moved() {
    let (store, main, _) = chain_with_a_fork();
    let known = put(&store, main[44], 45, 9);
    let raw = store.lock().unwrap().remove(&known).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (mut orch, _lanes) = start(dir.path(), 59, &store);
    orch.engine.on_timeout().unwrap();
    commit(&mut orch.engine, 60, main[45]);
    let path = waiting_commits_path(&dir.path().join("vote_log.bin"));
    let k = qc(&orch.engine, 61, known, true);
    let wrong = wrongly_signed(&orch.engine, 62, B256::repeat_byte(0x71));
    drop(orch);
    write_waiting_commits(&path, &[k, wrong]).unwrap();
    let good = std::fs::read(&path).unwrap();
    std::fs::write(&path, &good[..20]).unwrap();

    let (mut orch, _lanes) = start(dir.path(), 63, &store);
    let resolver = orch.engine.committed_head_resolver();
    assert_eq!(resolver.pending_commits(), 0);
    std::fs::write(&path, &good).unwrap();
    let later = B256::repeat_byte(0x72);
    let commit = qc(&orch.engine, 90, later, true);
    orch.engine.offer_commit(&commit);
    let waiting = vec![(60, main[45]), (61, known), (90, later)];
    assert_eq!(on_disk(dir.path()), waiting);
    assert!(!dir.path().join("waiting_commits.bin.unread").exists());
    assert_eq!(orch.engine.committed_head_resolver().pending_commits(), 2);
    assert!(!orch.engine.committed_head_diverged());
    store.lock().unwrap().insert(known, raw);
    orch.engine.recheck_committed_head().unwrap();
    assert!(orch.engine.committed_head_diverged());
}

/// What the unread file held shows the fork as soon as it is read, while a later commit is
/// about to take the lock file: the lock stays as it is.
#[test]
fn a_fork_shown_by_the_unread_file_leaves_the_lock() {
    let (store, main, _) = chain_with_a_fork();
    let known = put(&store, main[44], 45, 9);
    let dir = tempfile::tempdir().unwrap();
    let (mut orch, _lanes) = start(dir.path(), 59, &store);
    orch.engine.on_timeout().unwrap();
    commit(&mut orch.engine, 60, main[45]);
    let path = waiting_commits_path(&dir.path().join("vote_log.bin"));
    let k = qc(&orch.engine, 61, known, true);
    drop(orch);
    write_waiting_commits(&path, &[k]).unwrap();
    let good = std::fs::read(&path).unwrap();
    std::fs::write(&path, &good[..20]).unwrap();

    let (mut orch, _lanes) = start(dir.path(), 63, &store);
    std::fs::write(&path, &good).unwrap();
    let later = qc(&orch.engine, 90, B256::repeat_byte(0x72), true);
    orch.engine.offer_commit(&later);
    assert!(orch.engine.committed_head_diverged());
    assert_eq!(lock_on_disk(dir.path()), Some((60, main[45])));
    assert_eq!(std::fs::read(&path).unwrap(), good);
}

/// An abstaining member with a known commit above its view has its first snapshot when it
/// takes a vote floor, not only with the next one.
#[test]
fn a_known_commit_above_the_view_does_not_put_off_the_first_snapshot() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
    let last = qc(&probe, 60, main[45], true);
    let (mut orch, _lanes) = start_with(dir.path(), 61, last, || links_of(&store));
    orch.engine.allow_floor_from_reports();
    orch.engine.abstain_without_vote_floor();
    let snapshot = dir.path().join("consensus_state.json");
    orch.state_file = Some(snapshot.clone());
    let known = qc(&probe, 90, B256::repeat_byte(0x71), true);
    orch.engine.offer_commit(&known);
    assert_eq!(lock_on_disk(dir.path()).unwrap().0, 90);
    assert_eq!(orch.engine.current_view(), 61);
    orch.snapshot_before_vote_floor().unwrap();
    assert!(snapshot.exists());
    assert_eq!(orch.engine.current_view(), 91);
    assert!(orch.engine.is_abstaining());
}

const KILL_DIR: &str = "N42_TEST_WAITING_KILL_DIR";

/// No marker file; the committed head S comes from the snapshot and K, on another chain and
/// without a header, waits. The process is killed after the file of the waiting commits, or
/// after the marker, or not at all. After each a start knows S and K, and the header shows
/// the fork.
#[test]
fn a_kill_between_the_three_writes_loses_neither_commit() {
    let (store, main, _) = chain_with_a_fork();
    let known = put(&store, main[44], 45, 9);
    let raw = store.lock().unwrap().remove(&known).unwrap();
    let keys = tempfile::tempdir().unwrap();
    let (probe, _) = engine_at(1, keys.path().join("p.bin"), Arc::new(Unasked));
    let s = qc(&probe, 60, main[45], true);
    if let Some(dir) = std::env::var_os(KILL_DIR) {
        let dir = std::path::Path::new(&dir);
        let (mut orch, _lanes) = start_with(dir, 61, s, || links_of(&store));
        crate::persistence::record_journal_open(&dir.join("vote_log.bin")).unwrap();
        commit(&mut orch.engine, 61, known);
        return;
    }
    let module = module_path!();
    let name = format!(
        "{}::a_kill_between_the_three_writes_loses_neither_commit",
        module.split_once("::").unwrap().1
    );
    for point in ["waiting_commits_persisted", "committed_head_persisted", ""] {
        let kill = !point.is_empty();
        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([name.as_str(), "--exact"])
            .env(KILL_DIR, dir.path())
            .env_remove("N42_QUALIFICATION_ABORT_AT");
        if kill {
            child.env("N42_QUALIFICATION_ABORT_AT", point);
        }
        let output = child.output().unwrap();
        assert_eq!(output.status.success(), !kill, "{output:?}");
        assert_eq!(
            on_disk(dir.path()),
            vec![(60, main[45]), (61, known)],
            "{point}"
        );
        let marker = crate::persistence::load_committed_head(&dir.path().join("vote_log.bin"));
        let marked = marker.unwrap().is_some();
        assert_eq!(marked, point != "waiting_commits_persisted", "{point}");
        let locked = lock_on_disk(dir.path()) == Some((61, known));
        assert_eq!(locked, !kill, "{point}");

        let (mut orch, _lanes) = start_with(dir.path(), 61, s.clone(), || links_of(&store));
        let resolver = orch.engine.committed_head_resolver();
        assert_eq!(resolver.committed_view(), Some(60), "{point}");
        assert_eq!(resolver.pending_commits(), 1, "{point}");
        assert!(!orch.engine.committed_head_diverged(), "{point}");
        store.lock().unwrap().insert(known, raw.clone());
        orch.engine.recheck_committed_head().unwrap();
        assert!(orch.engine.committed_head_diverged(), "{point}");
        store.lock().unwrap().remove(&known);
    }
}

/// The committed head's certificate of view 70 is the marker, and one of view 60 came later:
/// while another commit waits the file holds both. A commit of view 65 for another block,
/// without a header, is between them after a start: the fork. Without the file it is not
/// seen yet.
#[test]
fn both_certificates_of_the_committed_head_are_known_after_a_start() {
    for file in [true, false] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let (mut orch, _lanes) = start(dir.path(), 69, &store);
        orch.engine.on_timeout().unwrap();
        commit(&mut orch.engine, 70, main[45]);
        // The headers do not lead down to genesis: only the certificates decide.
        store.lock().unwrap().remove(&main[40]).unwrap();
        let lower = qc(&orch.engine, 60, main[45], true);
        orch.engine.offer_commit(&lower);
        assert_eq!(on_disk(dir.path()), vec![], "nothing waits");
        let later = B256::repeat_byte(0x72);
        commit(&mut orch.engine, 80, later);
        let waiting = vec![(60, main[45]), (70, main[45]), (80, later)];
        assert_eq!(on_disk(dir.path()), waiting);
        let between = qc(&orch.engine, 65, B256::repeat_byte(0x71), true);
        let view = orch.engine.current_view();
        drop(orch);
        if !file {
            std::fs::remove_file(dir.path().join("waiting_commits.bin")).unwrap();
        }
        let (mut orch, _lanes) = start(dir.path(), view, &store);
        assert!(!orch.engine.committed_head_diverged());
        orch.engine.offer_commit(&between);
        assert_eq!(orch.engine.committed_head_diverged(), file);
    }
}
