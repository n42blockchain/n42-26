use super::export::{Request, check, export, export_with, read_mark};
use super::format::{ChainPart, HandoverFile, LockBlock};
use super::tests::{block_with, member, qc};
use super::*;
use crate::block_journal::{BLOCK_JOURNAL_FILE, BlockJournal, Durability};
use crate::persistence::{self as p, ConsensusSnapshot, FileVoteLog, RETIRED_FILE};
use crate::view_entry::{OsJournalIo, ViewEntryWriter};
use n42_consensus::{EntryCertificate, VoteLogWriter};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

/// The directory of a member that has ended, and its log beside it: committed in view 547,
/// two blocks above it, locked in view 563 on the last one, a Timeout in view 565.
pub(super) struct Ended {
    pub(super) root: tempfile::TempDir,
    blocks: [B256; 3],
}

fn snapshot(view: u64, lock: QuorumCertificate, commit: QuorumCertificate) -> ConsensusSnapshot {
    ConsensusSnapshot {
        version: p::SNAPSHOT_VERSION,
        current_view: view,
        locked_qc: lock,
        last_committed_qc: commit,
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

impl Ended {
    pub(super) fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("consensus");
        std::fs::create_dir(&dir).unwrap();
        let (journal, _) = BlockJournal::open(dir.join(BLOCK_JOURNAL_FILE)).unwrap();
        let mut parent = B256::repeat_byte(9);
        let persisted = crate::block_journal::tests::FixedPersisted::default();
        persisted.0.lock().unwrap().extend([parent; 10]);
        journal.set_persisted_chain(Arc::new(persisted));
        let blocks = [(10, 547), (11, 560), (12, 563)].map(|(number, view)| {
            let (hash, rlp) = block_with(number, parent, view, |header| {
                header.header.slot_number = Some(number)
            });
            let block = n42_network::decode_profile1_block_rlp(&rlp).unwrap();
            let execution = crate::replay_import::build_gov5_gossip_execution_data(&block).unwrap();
            let data =
                crate::orchestrator::block_data_from_execution(hash, view, 1, &execution).unwrap();
            journal.note_lineage(hash, parent, number);
            journal.stage_data(hash, view, Arc::new(data));
            let written = journal.ensure_durable(hash).unwrap();
            assert!(matches!(written, Durability::Durable(_)));
            parent = hash;
            hash
        });
        let ended = Self { root, blocks };
        let committed = qc(547, blocks[0], Domain::Commit);
        let lock = qc(563, blocks[2], Domain::Prepare);
        let log = ended.log();
        p::save_consensus_state(
            &ended.dir().join("consensus_state.json"),
            &snapshot(560, committed.clone(), committed.clone()),
        )
        .unwrap();
        p::write_committed_head(&log, &committed).unwrap();
        let record = FileVoteLog::open(log.clone()).unwrap();
        record.record_vote(563).unwrap();
        record.record_lock(&lock).unwrap();
        record.record_commit_vote(563).unwrap();
        record.record_timeout(565).unwrap();
        ended.write_log("0", "2");
        ended
    }

    pub(super) fn dir(&self) -> PathBuf {
        self.root.path().join("consensus")
    }

    fn log(&self) -> PathBuf {
        self.dir().join("vote_log.bin")
    }

    fn write_log(&self, records: &str, index: &str) {
        let journal = self.dir().join(BLOCK_JOURNAL_FILE);
        let text = format!(
            "INFO n42::cli: AM35 block journal opened \u{1b}[3mpath\u{1b}[0m\u{1b}[2m=\u{1b}[0m{} \u{1b}[3mrecords\u{1b}[0m\u{1b}[2m=\u{1b}[0m{records}\n\
             INFO n42::cli: validator identity resolved validator_index={index} validator_count=4\n\
             INFO n42::cli: no consensus snapshot found, starting fresh\n\
             INFO process_event{{view=900}}: own signature kind=timeout view=565 block=none\n",
            journal.display()
        );
        std::fs::write(self.root.path().join("node.log"), text).unwrap();
    }

    pub(super) fn with<T>(&self, out: &str, run: impl FnOnce(&Request<'_>) -> T) -> T {
        run(&Request {
            dir: &self.dir(),
            out: &self.root.path().join(out),
            member: &member(),
            logs: &[self.root.path().join("node.log")],
            now: 1_766_500_000,
            tool_version: "1",
        })
    }

    /// The refusal, after which every file is as it was.
    fn refused(&self) -> String {
        let before = tree(self.root.path());
        let error = self.with("out", export).expect_err("refused").to_string();
        assert_eq!(tree(self.root.path()), before, "{error}");
        error
    }

    fn file(&self) -> HandoverFile {
        self.with("out", check).unwrap().file
    }
}

/// Every file below `dir` with its bytes; the lock file of a process says nothing.
pub(super) fn tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.insert(path.clone(), Vec::new());
            files.extend(tree(&path));
        } else if !path.ends_with(crate::dir_lock::LOCK_FILE) {
            files.insert(path.clone(), std::fs::read(&path).unwrap());
        }
    }
    files
}

#[test]
fn an_export_reads_back_and_retires_the_directory() {
    let ended = Ended::new();
    let record = std::fs::read(ended.log()).unwrap();
    let made = ended.with("out", export).unwrap();
    let read = Handover::read(&ended.root.path().join("out")).unwrap();
    assert_eq!((read.sha256, &read.file), (made.sha256, &made.file));
    let verified = read.verify(&member()).unwrap();
    assert_eq!((verified.signed_up_to, verified.lock.view), (565, 563));
    assert_eq!(verified.domain, Domain::Prepare);
    assert_eq!(verified.commit.unwrap().height, Some(10));
    let handed: Vec<_> = verified.blocks.iter().map(|block| block.hash).collect();
    assert_eq!(handed, ended.blocks[1..]);
    assert_eq!(made.least_floor, 568);
    assert_eq!(made.file.chain, ChainPart::Whole);
    // The vote record stays byte for byte, and no node starts there.
    assert_eq!(std::fs::read(ended.log()).unwrap(), record);
    assert_eq!(
        read_mark(&ended.dir()).unwrap().unwrap().sha256,
        made.sha256
    );
    p::refuse_retired(&[&ended.dir()]).unwrap_err();
    let left: Vec<_> = std::fs::read_dir(ended.root.path()).unwrap().collect();
    assert_eq!(left.len(), 3, "{left:?}");
}

#[test]
fn a_check_writes_nothing() {
    let ended = Ended::new();
    let before = tree(ended.root.path());
    assert_eq!(ended.with("out", check).unwrap().least_floor, 568);
    assert_eq!(tree(ended.root.path()), before);
}

#[test]
fn an_export_made_again_gives_the_same_file_or_none() {
    let ended = Ended::new();
    let first = ended.with("out", export).unwrap();
    let again = ended.with("again", |request| {
        export(&Request {
            now: 5,
            tool_version: "2",
            ..*request
        })
    });
    assert_eq!(again.unwrap().sha256, first.sha256);
    let bytes =
        |out: &str| std::fs::read(ended.root.path().join(out).join("handover.json")).unwrap();
    assert_eq!(bytes("out"), bytes("again"));
    // A record that is another now gives another file.
    let record = std::fs::read(ended.log()).unwrap();
    FileVoteLog::open(ended.log())
        .unwrap()
        .record_timeout(566)
        .unwrap();
    assert!(
        ended
            .with("other", export)
            .unwrap_err()
            .to_string()
            .contains("made now is another")
    );
    std::fs::write(ended.log(), record).unwrap();
    std::fs::write(ended.dir().join(super::seal::USED_FILE), "").unwrap();
    let error = ended.with("other", export).unwrap_err();
    assert!(matches!(error, HandoverError::Used), "{error}");
}

/// Whatever was reached, there is no file without a retired directory, and the same
/// command goes on.
#[test]
fn a_stop_at_each_step_is_made_good() {
    for stop in ["mark", "bar", "file", "name"] {
        let ended = Ended::new();
        let stopped = ended.with("out", |request| {
            export_with(request, &|step| match step == stop {
                true => Err(HandoverError::NotWhole("stopped".to_owned())),
                false => Ok(()),
            })
        });
        stopped.unwrap_err();
        assert!(!ended.root.path().join("out").exists());
        let retired = ended.dir().join(RETIRED_FILE).exists();
        assert_eq!(retired, stop != "mark");
        for (path, _) in tree(ended.root.path()) {
            assert!(retired || !path.ends_with("handover.json"), "{path:?}");
        }
        // Another process has another number; here the part of the first is moved away.
        for entry in std::fs::read_dir(ended.root.path()).unwrap() {
            let path = entry.unwrap().path();
            if path.to_string_lossy().contains(".part-") {
                std::fs::rename(&path, ended.root.path().join("moved")).unwrap();
            }
        }
        ended.with("out", export).unwrap();
        Handover::read(&ended.root.path().join("out"))
            .unwrap()
            .verify(&member())
            .unwrap();
    }
}

#[test]
fn a_directory_in_use_gives_no_file() {
    let ended = Ended::new();
    let held = crate::dir_lock::take(&ended.dir()).unwrap();
    ended.with("out", export).unwrap_err();
    drop(held);
    ended.with("out", export).unwrap();
}

/// A program that takes no lock on its directory is found by its open files, and does not
/// start in a retired one.
#[test]
fn a_program_without_the_lock_is_kept_out() {
    let ended = Ended::new();
    let open = std::fs::File::open(ended.log()).unwrap();
    let mut other = std::process::Command::new("sleep")
        .arg("60")
        .stdin(open)
        .spawn()
        .unwrap();
    let error = ended.with("out", export).unwrap_err().to_string();
    other.kill().unwrap();
    other.wait().unwrap();
    assert!(error.contains(&other.id().to_string()), "{error}");
    let bar = ended.dir().join("epoch_schedule.json");
    std::fs::write(&bar, "{}").unwrap();
    assert!(ended.refused().contains("epoch_schedule.json"));
    std::fs::remove_file(&bar).unwrap();
    ended.with("out", export).unwrap();
    let text = std::fs::read_to_string(&bar).unwrap();
    assert!(text.starts_with("RETIRED"), "{text}");
    // One that starts before the bar is there leaves no file until it has ended.
    let ended = Ended::new();
    let late = std::cell::RefCell::new(None);
    let error = ended.with("out", |request| {
        export_with(request, &|step| {
            if step == "bar" {
                let open = std::fs::File::open(ended.log()).unwrap();
                let run = std::process::Command::new("sleep")
                    .arg("60")
                    .stdin(open)
                    .spawn();
                *late.borrow_mut() = Some(run.unwrap());
            }
            Ok(())
        })
    });
    let mut late = late.into_inner().unwrap();
    late.kill().unwrap();
    late.wait().unwrap();
    assert!(error.unwrap_err().to_string().contains("open"));
    assert!(!ended.root.path().join("out").exists());
    ended.with("again", export).unwrap();
    // One that signs then and is gone again: no file, from the same command neither.
    let ended = Ended::new();
    let error = ended.with("out", |request| {
        export_with(request, &|step| {
            if step == "bar" {
                let log = FileVoteLog::open(ended.log()).unwrap();
                log.record_timeout(566).unwrap();
            }
            Ok(())
        })
    });
    assert!(error.unwrap_err().to_string().contains("changed"));
    let error = ended.with("again", export).unwrap_err();
    assert!(matches!(error, HandoverError::OtherFile { .. }), "{error}");
}

#[test]
fn the_output_is_new_and_outside() {
    let ended = Ended::new();
    for out in ["consensus/out", "consensus", "node.log", "none/out"] {
        ended.with(out, export).unwrap_err();
    }
    assert!(!ended.dir().join(RETIRED_FILE).exists());
}

#[test]
fn a_member_that_halted_gives_no_file() {
    for name in [
        crate::halt::HALT_FILE,
        crate::halt::FINAL_HALT_FILE,
        crate::committed_head_resolver::DIVERGENCE_FLAG_FILE,
        crate::committed_head_resolver::FORK_EVIDENCE_FILE,
        p::RESTORE_CORRUPTION_MARKER_FILE,
    ] {
        let ended = Ended::new();
        std::fs::write(ended.dir().join(name), "").unwrap();
        assert!(ended.refused().contains(name));
        // Cut off while it was written: the member was about to halt.
        let ended = Ended::new();
        std::fs::write(ended.dir().join(format!("{name}.tmp")), "").unwrap();
        assert!(ended.refused().contains(name));
    }
    for line in crate::stop_lines::STOP_LINES {
        let ended = Ended::new();
        let path = ended.root.path().join("node.log");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{text}ERROR {line} more\n")).unwrap();
        assert!(ended.refused().contains("the line of a halt"), "{line}");
    }
}

#[test]
fn the_logs_have_to_show_the_first_start_of_this_validator() {
    let ended = Ended::new();
    ended.write_log("3", "2");
    assert!(ended.refused().contains("first start"));
    ended.write_log("0", "1");
    assert!(ended.refused().contains("of validator 1"));
    ended.write_log("0", "2");
    let path = ended.root.path().join("node.log");
    let good = std::fs::read_to_string(&path).unwrap();
    // A journal that was emptied, at a later start.
    std::fs::write(&path, good.replace("starting fresh", "")).unwrap();
    assert!(ended.refused().contains("first start"));
    std::fs::write(
        &path,
        format!("WARN block journal: dropped a torn or damaged tail\n{good}"),
    )
    .unwrap();
    assert!(ended.refused().contains("first start"));
    // A signature that the directory doesn't know.
    std::fs::write(&path, good.replace("view=565", "view=567")).unwrap();
    assert!(ended.refused().contains("older than its logs"));
    let heard = n42_consensus::SIGNED_ELSEWHERE;
    for (written, taken) in [("true", true), ("false", false)] {
        std::fs::write(
            &path,
            format!("{good}ERROR {heard}. More view=3 written={written}\n"),
        )
        .unwrap();
        assert_eq!(ended.with("out", check).is_ok(), taken);
    }
    std::fs::write(&path, [0x1f, 0x8b, 8, 0]).unwrap();
    assert!(ended.refused().contains("compressed"));
}

/// The note of the first start stands for the old logs; what the logs that are given say
/// still counts.
#[test]
fn a_note_of_the_first_start_stands_for_the_old_logs() {
    use crate::first_start::{FirstStart, add_halt, begin};
    let noted = |chain: B256, key: u32| {
        let ended = Ended::new();
        let away = ended.root.path().join("away");
        std::fs::rename(ended.dir(), &away).unwrap();
        let key = member().validators.get_public_key(key).unwrap().to_bytes();
        begin(&ended.dir(), chain, &key, FirstStart::New {}, "1").unwrap();
        let note = std::fs::read(ended.dir().join("first_start.json")).unwrap();
        std::fs::remove_dir_all(ended.dir()).unwrap();
        std::fs::rename(&away, ended.dir()).unwrap();
        std::fs::write(ended.dir().join("first_start.json"), note).unwrap();
        ended
    };
    let bare = |ended: &Ended| {
        ended.with("bare", |request| {
            check(&Request {
                logs: &[],
                ..*request
            })
        })
    };
    let (chain, index) = (member().genesis_hash, member().index);
    let ended = noted(chain, index);
    let file = bare(&ended).unwrap().file;
    assert_eq!(file.signed_up_to, 565);
    let hashed = |name: &str| {
        file.records
            .iter()
            .any(|r| r.name == name && r.len.is_some())
    };
    assert!(hashed("first_start.json"));
    // The first start is in no log.
    ended.write_log("3", "2");
    ended.with("out", check).unwrap();
    ended.write_log("3", "1");
    assert!(ended.refused().contains("of validator 1"));
    let line = crate::stop_lines::STOP_LINES[0];
    std::fs::write(ended.root.path().join("node.log"), format!("{line}\n")).unwrap();
    assert!(ended.refused().contains("the line of a halt"));
    // A noted halt, also when its own files are gone.
    add_halt(&ended.dir(), "a halt of old").unwrap();
    let error = bare(&ended).unwrap_err().to_string();
    assert!(error.contains("a halt of old"), "{error}");
    let refused = |ended: Ended| bare(&ended).unwrap_err().to_string();
    assert!(refused(noted(B256::ZERO, index)).contains("another chain"));
    assert!(refused(noted(chain, index + 1)).contains("not of validator"));
    let ended = noted(chain, index);
    std::fs::write(ended.dir().join("first_start.json"), "{").unwrap();
    bare(&ended).unwrap_err();
    // No note: the logs have to show it.
    assert!(refused(Ended::new()).contains("first start"));
}

#[test]
fn a_record_that_does_not_say_all_gives_no_file() {
    // No signature on record.
    let ended = Ended::new();
    std::fs::remove_file(ended.log()).unwrap();
    std::fs::remove_file(ended.dir().join("locked_qc.bin")).unwrap();
    std::fs::write(ended.log(), [0; 32]).unwrap();
    assert!(ended.refused().contains("shows no signature"));
    // Lost: the member abstains.
    let ended = Ended::new();
    let mut record = std::fs::read(ended.log()).unwrap();
    record[24..32].copy_from_slice(&n42_consensus::VOTE_FLOOR_UNKNOWN.to_le_bytes());
    std::fs::write(ended.log(), record).unwrap();
    assert!(ended.refused().contains("lost"));
    // A floor that the lock has not passed.
    for (floor, passed) in [(562, true), (563, false), (600, false)] {
        let ended = Ended::new();
        let mut record = std::fs::read(ended.log()).unwrap();
        record[24..32].copy_from_slice(&u64::to_le_bytes(floor));
        std::fs::write(ended.log(), record).unwrap();
        match passed {
            true => assert_eq!(ended.file().signed_parts.floor, Some(floor)),
            false => assert!(ended.refused().contains("not above its vote floor")),
        }
    }
    for (name, bytes) in [
        ("vote_log.bin", &[1; 24][..]),
        ("locked_qc.bin", b"x"),
        ("committed_head.bin", b"x"),
        ("consensus_state.json", b"x"),
        ("waiting_commits.bin", b"x"),
        ("view_entry.bin", b"x"),
        ("timeout_count.bin", b"x"),
        ("signer_state.bin", b"x"),
        ("vote_record_loss", b"x"),
        ("vote_floor_request", b"x"),
    ] {
        let ended = Ended::new();
        std::fs::write(ended.dir().join(name), bytes).unwrap();
        ended.refused();
    }
    for name in ["locked_qc.bin", "consensus_state.json"] {
        let ended = Ended::new();
        std::fs::remove_file(ended.dir().join(name)).unwrap();
        ended.refused();
    }
}

#[test]
fn the_highest_of_all_counts() {
    // The view entered, and the certificate that led there: higher than the lock.
    let ended = Ended::new();
    let entry = qc(570, ended.blocks[2], Domain::Prepare);
    ViewEntryWriter::new(&ended.log())
        .write(&OsJournalIo, &EntryCertificate::Qc(entry))
        .unwrap();
    let file = ended.file();
    assert_eq!((file.signed_up_to, file.lock.view), (571, 570));
    // A later commit that this member never locked on: its block isn't held.
    let ended = Ended::new();
    let later = qc(566, B256::repeat_byte(7), Domain::Commit);
    p::write_committed_head(&ended.log(), &later).unwrap();
    let file = ended.file();
    assert_eq!((file.signed_up_to, file.lock.view), (567, 566));
    assert_eq!(file.lock_block, LockBlock::Committed);
    assert_eq!(file.commit.unwrap().height, None);
    // The snapshot is ahead of the record.
    let ended = Ended::new();
    let lock = qc(563, ended.blocks[2], Domain::Prepare);
    let committed = qc(547, ended.blocks[0], Domain::Commit);
    let path = ended.dir().join("consensus_state.json");
    p::save_consensus_state(&path, &snapshot(590, lock, committed)).unwrap();
    assert_eq!(ended.file().signed_up_to, 590);
}

/// The other slot of the entry record: the higher certificate counts, and a damaged one
/// may have been the higher.
#[test]
fn both_entries_count() {
    let ended = Ended::new();
    let mut entries = ViewEntryWriter::new(&ended.log());
    for view in [570, 568] {
        let entry = qc(view, ended.blocks[2], Domain::Prepare);
        entries
            .write(&OsJournalIo, &EntryCertificate::Qc(entry))
            .unwrap();
    }
    assert_eq!(ended.file().lock.view, 570);
    let path = ended.dir().join("view_entry.bin");
    let mut raw = std::fs::read(&path).unwrap();
    raw[40] ^= 1;
    std::fs::write(&path, raw).unwrap();
    assert!(ended.refused().contains("view_entry.bin is damaged"));
}

#[test]
fn a_vote_log_behind_its_snapshot_gives_no_file() {
    let ended = Ended::new();
    let committed = qc(547, ended.blocks[0], Domain::Commit);
    let lock = qc(563, ended.blocks[2], Domain::Prepare);
    let mut later = snapshot(565, lock, committed);
    later.last_voted_view = 564;
    p::save_consensus_state(&ended.dir().join("consensus_state.json"), &later).unwrap();
    assert!(ended.refused().contains("later vote"));
}

#[test]
fn certificates_that_do_not_go_together_give_no_file() {
    // Two blocks in the lock's view.
    let ended = Ended::new();
    let other = qc(563, B256::repeat_byte(7), Domain::Commit);
    p::write_committed_head(&ended.log(), &other).unwrap();
    assert!(ended.refused().contains("two certified blocks"));
    // A committed head under a first-round certificate.
    let ended = Ended::new();
    let prepared = qc(550, ended.blocks[0], Domain::Prepare);
    p::write_committed_head(&ended.log(), &prepared).unwrap();
    assert!(ended.refused().contains("no commit certificate"));
    // Commits without their place, above the committed head and below it.
    let ended = Ended::new();
    let commit = qc(566, B256::repeat_byte(7), Domain::Commit);
    let path = ended.dir().join("consensus_state.json");
    p::save_consensus_state(&path, &snapshot(567, commit.clone(), commit)).unwrap();
    assert!(ended.refused().contains("waits for its place"));
    let ended = Ended::new();
    let below = qc(540, B256::repeat_byte(7), Domain::Commit);
    let path = crate::waiting_commits::waiting_commits_path(&ended.log());
    crate::waiting_commits::write_waiting_commits(&path, &[below]).unwrap();
    assert!(ended.refused().contains("waits for its place"));
    let ended = Ended::new();
    let waiting = qc(566, B256::repeat_byte(7), Domain::Commit);
    let path = crate::waiting_commits::waiting_commits_path(&ended.log());
    crate::waiting_commits::write_waiting_commits(&path, &[waiting]).unwrap();
    assert!(ended.refused().contains("waits for its place"));
}

#[test]
fn a_lock_without_its_block_says_so() {
    let ended = Ended::new();
    std::fs::remove_file(ended.dir().join(BLOCK_JOURNAL_FILE)).unwrap();
    let file = ended.file();
    assert_eq!(
        (file.lock_block, file.chain),
        (LockBlock::Missing, ChainPart::Part)
    );
    assert_eq!(file.commit.unwrap().height, None);
}
