use super::*;
use std::sync::atomic::AtomicU64;

const LIMIT: u64 = 5 * GB;
const LINE: &str = "STOPPED: disk space: /p has 4.00 GB free, limit 5.00 GB; make room and start again, nothing else";

fn at(device: u64, stops: bool, bytes: &Arc<AtomicU64>) -> Place {
    let bytes = bytes.clone();
    let free = move || {
        Ok(Free {
            bytes: bytes.load(SeqCst),
            inodes: None,
        })
    };
    Place {
        path: "/p".into(),
        device,
        stops,
        free: Box::new(free),
        low: 0,
        warned: None,
    }
}

fn watch_places(dir: &Path, places: Vec<Place>) -> (Arc<DiskGuard>, Watch) {
    let guard = DiskGuard::new(LIMIT, Vec::new(), PathBuf::new());
    let watch = Watch {
        guard: guard.clone(),
        places,
        reason: open_reason(dir).unwrap(),
        line: None,
        said: None,
    };
    (guard, watch)
}

/// A guard over one place whose free bytes are `bytes`, and its round.
pub(crate) fn guard_on(
    dir: &Path,
    bytes: &Arc<AtomicU64>,
) -> (
    Arc<DiskGuard>,
    impl FnMut(Instant, &mut dyn Write) -> bool + use<>,
) {
    let (guard, mut watch) = watch_places(dir, vec![at(1, true, bytes)]);
    (guard, move |now, out| watch.look(now, out))
}

fn reason(dir: &Path) -> String {
    let bytes = std::fs::read(dir.join(REASON_FILE)).unwrap();
    assert_eq!(bytes.len(), REASON_BYTES);
    String::from_utf8(bytes).unwrap()
}

#[test]
fn two_low_readings_in_a_row_stop_and_one_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = Arc::new(AtomicU64::new(4 * GB));
    let (guard, mut look) = guard_on(dir.path(), &bytes);
    guard.set_position(|| "height: 7\nview: 9".into());
    assert!(reason(dir.path()).starts_with("running since unix "));
    let (now, mut out) = (Instant::now(), Vec::new());
    for free in [4, 6, 4, 5] {
        bytes.store(free * GB, SeqCst);
        assert!(!look(now, &mut out));
        assert!(!guard.no_records.load(SeqCst) && guard.stopped.get().is_none());
    }
    assert!(out.is_empty());
    bytes.store(4 * GB, SeqCst);
    assert!(!look(now, &mut out));
    assert!(look(now, &mut out));
    assert!(guard.no_records.load(SeqCst));
    assert_eq!(guard.stopped.get().unwrap(), LINE);
    assert_eq!(String::from_utf8(out).unwrap(), format!("{LINE}\n"));
    let reason = reason(dir.path());
    assert!(reason.starts_with(LINE) && reason.contains("\nheight: 7\nview: 9\n"));

    // The next start writes over it.
    open_reason(dir.path()).unwrap();
    let next = self::reason(dir.path());
    assert!(next.starts_with("running since unix ") && !next.contains("STOPPED"));
}

/// A disk with only the debug log on it warns and stops nothing; few inodes stop.
#[test]
fn what_stops_and_what_only_warns() {
    let dir = tempfile::tempdir().unwrap();
    let none = Arc::new(AtomicU64::new(0));
    let (_, mut watch) = watch_places(dir.path(), vec![at(1, false, &none)]);
    for _ in 0..5 {
        assert!(!watch.look(Instant::now(), &mut Vec::new()));
    }
    let free = |inodes| Free {
        bytes: 100 * GB,
        inodes,
    };
    assert!(free(None).below(LIMIT).is_none());
    assert!(free(Some(MIN_INODES)).below(LIMIT).is_none());
    let (free, limit) = free(Some(12)).below(LIMIT).unwrap();
    assert_eq!(
        (free.as_str(), limit.as_str()),
        ("12 inodes", "10000 inodes")
    );
}

/// Evidence that is not on disk holds the stop, not the silence.
#[test]
fn no_stop_before_the_evidence_is_on_disk() {
    use crate::halt::{Halt, HaltEvidence, HaltReason};
    let dir = tempfile::tempdir().unwrap();
    let halt = Arc::new(Halt::open(dir.path()).unwrap());
    let blocker = dir.path().join("profile1_halt.json.tmp");
    std::fs::create_dir(&blocker).unwrap();
    halt.trip(HaltEvidence {
        reason: HaltReason::ConflictingCommit {
            number: 7,
            committed: Default::default(),
            conflicting: Default::default(),
        },
        view: 9,
        commit_qc: None,
        at_unix_ms: 1,
    });
    let bytes = Arc::new(AtomicU64::new(4 * GB));
    let (guard, mut look) = guard_on(dir.path(), &bytes);
    guard.wait_for_evidence(&halt, |halt| halt.is_unwritten());
    let (start, mut out) = (Instant::now(), Vec::new());
    for round in 0..37 {
        assert!(!look(start + round * LOOK_EVERY, &mut out));
        // Room that comes back does not let it sign again.
        if round == 20 {
            bytes.store(100 * GB, SeqCst);
        }
        assert_eq!(guard.no_records.load(SeqCst), round > 0);
    }
    // 5 s to 180 s: at 5, 65 and 125 s.
    let said = String::from_utf8(out).unwrap();
    assert_eq!(
        said.matches("NOT STOPPED: disk space: /p has 4.00 GB free")
            .count(),
        3
    );
    assert_eq!(said.lines().count(), 3);
    assert!(reason(dir.path()).starts_with("running"));

    std::fs::remove_dir(&blocker).unwrap();
    assert!(halt.ensure_written());
    assert!(look(start, &mut Vec::new()));
    assert!(reason(dir.path()).starts_with(LINE));
}

/// The last answer of a holder that is gone stays.
#[test]
fn evidence_that_was_lost_with_its_holder_still_counts() {
    let guard = DiskGuard::new(LIMIT, Vec::new(), PathBuf::new());
    let (holder, other) = (Arc::new(true), Arc::new(false));
    guard.wait_for_evidence(&holder, |it| *it);
    guard.wait_for_evidence(&other, |it| *it);
    assert!(guard.evidence_unwritten());
    drop((holder, other));
    assert!(guard.evidence_unwritten());
}

#[test]
fn an_output_that_always_fails_changes_nothing() {
    struct Full;
    impl Write for Full {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::StorageFull.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::ErrorKind::StorageFull.into())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let (guard, mut look) = guard_on(dir.path(), &Arc::new(AtomicU64::new(4 * GB)));
    assert!(!look(Instant::now(), &mut Full));
    assert!(look(Instant::now(), &mut Full));
    assert_eq!(guard.stopped.get().unwrap(), LINE);
    assert!(reason(dir.path()).starts_with(LINE));
}

#[test]
fn each_file_system_is_asked_once() {
    let asked: Vec<_> = (0..3).map(|_| Arc::new(AtomicU64::new(100 * GB))).collect();
    let places = once_each(vec![
        at(1, false, &asked[0]),
        at(1, true, &asked[1]),
        at(2, true, &asked[2]),
    ]);
    let seen: Vec<_> = places.iter().map(|it| (it.device, it.stops)).collect();
    assert_eq!(seen, [(1, true), (2, true)]);
    // The second one is seen too.
    let dir = tempfile::tempdir().unwrap();
    let (_, mut watch) = watch_places(dir.path(), places);
    asked[2].store(4 * GB, SeqCst);
    assert!(!watch.look(Instant::now(), &mut Vec::new()));
    assert!(watch.look(Instant::now(), &mut Vec::new()));

    // The real ones: a directory that is not there yet counts as the one above it.
    let missing = dir.path().join("a/b");
    let found = super::places(&[dir.path().into(), missing], dir.path()).unwrap();
    let here = std::fs::metadata(dir.path()).unwrap().dev();
    assert_eq!(found.iter().filter(|it| it.device == here).count(), 1);
    assert!(free_on(&File::open(dir.path()).unwrap()).unwrap().bytes > 0);
}

/// A file system that does not answer holds the guard's thread only.
#[test]
fn a_reader_that_hangs_blocks_nobody_else() {
    let dir = tempfile::tempdir().unwrap();
    let (answer, wait) = std::sync::mpsc::channel::<()>();
    let (asked, was_asked) = std::sync::mpsc::channel::<()>();
    let mut place = at(1, true, &Arc::default());
    place.free = Box::new(move || {
        asked.send(()).unwrap();
        let _ = wait.recv();
        Err(io::ErrorKind::TimedOut.into())
    });
    let (guard, mut watch) = watch_places(dir.path(), vec![place]);
    let thread = std::thread::spawn(move || watch.look(Instant::now(), &mut Vec::new()));
    was_asked.recv().unwrap();
    let log = crate::persistence::FileVoteLog::open(dir.path().join("vote_log.bin")).unwrap();
    let log = log.with_no_records(guard.no_records());
    n42_consensus::VoteLogWriter::record_vote(&log, 1).unwrap();
    guard.wait_for_evidence(&Arc::new(()), |()| false);
    guard.end_if_stopped();
    drop(answer);
    assert!(!thread.join().unwrap(), "no answer is no low reading");
}

/// Below the limit and the extra of a start: refused, with the line of a stop.
#[test]
fn a_start_needs_more_than_the_limit() {
    let bytes = Arc::new(AtomicU64::new(6 * GB));
    let mut places = vec![at(1, true, &bytes), at(2, false, &Arc::default())];
    assert_eq!(refusal(&mut places, LIMIT), None);
    bytes.store(6 * GB - 1, SeqCst);
    let line = refusal(&mut places, LIMIT).unwrap();
    assert_eq!(
        line,
        LINE.replace("4.00", "6.00")
            .replace("limit 5.00", "limit 6.00")
    );
}

#[test]
fn the_limit_is_taken_out_of_the_command_line() {
    let take = |args: &[&str]| take_limit(args.iter().map(OsString::from));
    let node = ["n42-node", "node"];
    assert_eq!(
        take(&node).unwrap(),
        (node.map(OsString::from).into(), LIMIT)
    );
    for (size, bytes) in [
        ("0", 0),
        ("16MB", 16_000_000),
        ("7 gb", 7 * GB),
        ("1T", 1_000 * GB),
        ("12", 12),
    ] {
        let joined = format!("{LIMIT_FLAG}={size}");
        for args in [
            vec!["n42-node", &joined, "node"],
            vec!["n42-node", LIMIT_FLAG, size, "node"],
        ] {
            assert_eq!(
                take(&args).unwrap(),
                (node.map(OsString::from).into(), bytes)
            );
        }
    }
    for bad in ["", "GB", "-1", "1.5GB", "5GiB", "99999999999TB"] {
        assert!(take(&["n42-node", LIMIT_FLAG, bad]).is_err(), "{bad:?}");
    }
    assert!(take(&["n42-node", LIMIT_FLAG]).is_err());
    let twice = format!("{LIMIT_FLAG}=1");
    assert!(take(&["n42-node", &twice, &twice]).is_err());
    let other = format!("{LIMIT_FLAG}s=1");
    assert_eq!(take(&["n42-node", &other]).unwrap().0.len(), 2);
}

/// The end of a process that stops, in a process of its own: an abort in the teardown finds
/// the reason recorded, and without one the code is 28.
#[test]
fn the_reason_is_there_before_the_teardown() {
    use std::os::unix::process::ExitStatusExt;
    const CHILD: &str = "DISK_GUARD_TEST_CHILD";
    if let Some(how) = std::env::var_os(CHILD) {
        let dir = PathBuf::from(std::env::var_os("DISK_GUARD_TEST_DIR").unwrap());
        let (guard, mut look) = guard_on(&dir, &Arc::new(AtomicU64::new(4 * GB)));
        std::thread::spawn(move || while !look(Instant::now(), &mut io::stderr()) {});
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build();
        runtime.unwrap().block_on(guard.stopped());
        if how == "abort" {
            std::process::abort();
        }
        guard.end_if_stopped();
        unreachable!("it stopped");
    }
    for (how, code, signal, lines) in [("abort", None, Some(6), 1), ("end", Some(28), None, 2)] {
        let dir = tempfile::tempdir().unwrap();
        let name = "disk_guard::tests::the_reason_is_there_before_the_teardown";
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--nocapture"])
            .env(CHILD, how)
            .env("DISK_GUARD_TEST_DIR", dir.path())
            .output()
            .unwrap();
        assert_eq!(
            (child.status.code(), child.status.signal()),
            (code, signal),
            "{how}"
        );
        assert_eq!(
            String::from_utf8_lossy(&child.stderr).matches(LINE).count(),
            lines,
            "{how}"
        );
        assert!(reason(dir.path()).starts_with(LINE), "{how}");
        // The next start goes on.
        open_reason(dir.path()).unwrap();
    }
}
