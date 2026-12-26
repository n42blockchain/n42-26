use super::*;
use alloy_primitives::U256;
use std::collections::BTreeMap;

const EVERY: u64 = 10;
const CHILD_DIR: &str = "N42_TEST_EXPORT_CHILD";
const BARE_DIR: &str = "N42_TEST_EXPORT_BARE";

fn hash(number: u64) -> B256 {
    B256::from(U256::from(1_000 + number))
}

fn operations(number: u64) -> Vec<QmdbOperation> {
    vec![QmdbOperation {
        key: B256::from(U256::from(number % 23)).0,
        value: Some(number.to_be_bytes().to_vec()),
    }]
}

/// One line of blocks above an origin at block 100, and what the tree is at its end.
struct Line {
    path: PathBuf,
    origin: QmdbBase,
    snapshot: QmdbSnapshot,
    tree: QmdbCompatTree,
    height: u64,
}

impl Line {
    /// The line of `height` blocks, for a directory that holds it already or is empty.
    fn at(dir: &Path, height: u64) -> Self {
        let mut tree = QmdbCompatTree::new();
        tree.set([0xff; 32], vec![1]);
        let origin = QmdbBase {
            identity: QmdbBaseIdentity {
                chain_id: 4400,
                genesis_hash: B256::repeat_byte(0x47),
                block_number: 100,
            },
            hash: hash(0),
            root: B256::from(tree.root()),
        };
        let snapshot = tree.snapshot();
        for number in 1..=height {
            tree.apply_sorted_ops(operations(number)).unwrap();
        }
        Self {
            path: dir.join("branches.bin"),
            origin,
            snapshot,
            tree,
            height,
        }
    }

    fn origin_tree(&self) -> QmdbLeafTree {
        leaf_tree_from_snapshot(&self.snapshot, self.origin.root).unwrap()
    }

    fn open_with(
        &self,
        limit: usize,
        committed: Option<B256>,
        check: BaseCheck<'_>,
    ) -> Result<(Gov5QmdbStateRootStore, BaseAtStart), Gov5QmdbStateRootError> {
        let (mut store, start) = Gov5QmdbStateRootStore::persistent_on_newest_base(
            self.origin,
            || Ok(self.origin_tree()),
            limit,
            self.path.clone(),
            committed,
            check,
        )?;
        store.rebase_every = EVERY;
        Ok((store, start))
    }

    fn open(
        &self,
        limit: usize,
    ) -> Result<(Gov5QmdbStateRootStore, BaseAtStart), Gov5QmdbStateRootError> {
        self.open_with(limit, Some(hash(self.height)), &|_, _| Ok(()))
    }

    fn root(&mut self) -> B256 {
        B256::from(self.tree.root())
    }

    fn grow(&mut self, store: &Gov5QmdbStateRootStore, blocks: u64) {
        for _ in 0..blocks {
            self.height += 1;
            let operations = operations(self.height);
            self.tree.apply_sorted_ops(operations.clone()).unwrap();
            let (parent, root) = (hash(self.height - 1), self.root());
            store
                .compute_and_commit(parent, hash(self.height), root, operations)
                .unwrap();
            wait_for_export(store);
        }
    }

    fn export(&self, height: u64) -> PathBuf {
        base_file_path(&export_stem(&self.path, 100 + height))
    }

    fn heights(&self) -> Vec<u64> {
        let bases = exported_blocks(&self.path).unwrap();
        (bases.iter())
            .map(|base| base.identity.block_number - 100)
            .collect()
    }
}

fn wait_for_export(store: &Gov5QmdbStateRootStore) {
    let started = std::time::Instant::now();
    while store.rebase_in_flight.load(Ordering::Acquire) {
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let entries = std::fs::read_dir(dir).unwrap();
    let paths = entries.map(|entry| entry.unwrap().path());
    (paths.filter(|path| path.is_file()))
        .map(|path| (path.clone(), std::fs::read(path).unwrap()))
        .collect()
}

/// Restarts carry a chain past the limit; without the exports it ends there.
#[test]
fn restarts_move_the_base_and_the_chain_goes_past_the_limit() {
    const LIMIT: usize = 30;
    let dir = tempfile::tempdir().unwrap();
    let mut line = Line::at(dir.path(), 0);
    let mut last = 0;
    while line.height < 100 {
        let (store, start) = line.open(LIMIT).unwrap();
        let base = start.base.identity.block_number - 100;
        assert_eq!(start.from_export, base > 0);
        assert!(base >= last && start.above as u64 == line.height - base);
        assert_eq!(start.above + start.room, LIMIT + 1);
        assert!(start.refused.iter().all(|why| why.contains("are needed")));
        assert_eq!(store.identity, start.base.identity);
        let head = line.root();
        assert_eq!(store.root_for(hash(line.height)).unwrap(), Some(head));
        assert_eq!(
            store.distance_from_base(hash(line.height)).unwrap(),
            Some(start.above)
        );
        last = base;
        line.grow(&store, 7);
        // The newest, the one below it and the base of this run at most.
        assert!(line.heights().len() <= 3);
    }
    assert!(last >= 70);
    // The base of the last run is the one below the newest; no unfinished file.
    assert_eq!(line.heights().len(), 2);
    assert!(
        files(dir.path())
            .keys()
            .all(|file| file.extension().unwrap() != "tmp")
    );
    // The control: the same directory without its exports.
    for height in line.heights() {
        std::fs::remove_file(line.export(height)).unwrap();
    }
    let before = files(dir.path());
    let error = line.open(LIMIT).unwrap_err();
    assert!(matches!(
        &error,
        Gov5QmdbStateRootError::NoBaseInReach { .. }
    ));
    assert!(
        error
            .to_string()
            .contains("no export of the tree can be the base: there is none")
    );
    assert_eq!(files(dir.path()), before);
    // One block above the limit can stand in a log, and none can follow it.
    assert!(line.open(line.height as usize - 1).is_err());
    let (store, start) = line.open(line.height as usize).unwrap();
    assert_eq!(start.room, 1);
    drop(store);
    // And its log is whole: with the room for it the origin carries it all.
    let (store, start) = line.open(200).unwrap();
    assert!(!start.from_export);
    let head = line.root();
    assert_eq!(store.root_for(hash(line.height)).unwrap(), Some(head));
}

/// Every reason not to take an export: the start says it, uses the origin where that is
/// in reach, and otherwise ends with the directory as it was.
#[test]
fn an_export_that_is_not_sound_is_never_the_base() {
    let made = tempfile::tempdir().unwrap();
    let mut line = Line::at(made.path(), 0);
    let (store, _) = line.open(100).unwrap();
    line.grow(&store, 45);
    // A side line that leaves the chain below the export.
    let side = |number: u64| B256::from(U256::from(9_000 + number));
    let mut tree = Line::at(made.path(), 25).tree;
    for number in 26..=37 {
        tree.apply_sorted_ops(operations(number + 5)).unwrap();
        let parent = if number == 26 {
            hash(25)
        } else {
            side(number - 1)
        };
        let root = B256::from(tree.root());
        store
            .compute_and_commit(parent, side(number), root, operations(number + 5))
            .unwrap();
        wait_for_export(&store);
    }
    drop(store);
    assert_eq!(line.heights(), [40, 30]);
    let good = Line::at(made.path(), 30);
    let whole = std::fs::read(line.export(30)).unwrap();
    // The export at 30 with one word of its header changed; the digest is right.
    let named = |change: &dyn Fn(&mut QmdbBase)| {
        let mut base = QmdbBase {
            identity: QmdbBaseIdentity {
                block_number: 130,
                ..good.origin.identity
            },
            hash: hash(30),
            root: B256::ZERO,
        };
        let tree = Line::at(made.path(), 30).tree;
        base.root = B256::from(tree.root());
        let leaf = leaf_tree_from_snapshot(&tree.snapshot(), base.root).unwrap();
        change(&mut base);
        let mut bytes = Vec::new();
        leaf.write_leaf_form_v2(
            &mut bytes,
            base.identity.chain_id,
            &base.identity.genesis_hash.0,
            base.identity.block_number,
            &base.hash.0,
            &base.root.0,
        )
        .unwrap();
        bytes
    };
    let mut flipped = whole.clone();
    let middle = flipped.len() - 60;
    flipped[middle] ^= 1;
    let allow: BaseCheck<'_> = &|_, _| Ok(());
    let refuse: BaseCheck<'_> = &|_, _| Err("not on this chain".to_owned());
    type Case<'a> = (&'a str, Option<Vec<u8>>, B256, BaseCheck<'a>, &'a str);
    let cases: Vec<Case<'_>> = vec![
        ("sound", Some(whole.clone()), hash(45), allow, ""),
        ("rewritten", Some(named(&|_| ())), hash(45), allow, ""),
        ("missing", None, hash(45), allow, "are needed"),
        (
            "cut",
            Some(whole[..whole.len() - 9].to_vec()),
            hash(45),
            allow,
            "block 130",
        ),
        (
            "no header",
            Some(whole[..40].to_vec()),
            hash(45),
            allow,
            "130.base.qmdb",
        ),
        ("flipped", Some(flipped), hash(45), allow, "block 130"),
        (
            "root",
            Some(named(&|b| b.root = hash(1))),
            hash(45),
            allow,
            "it names root",
        ),
        (
            "height",
            Some(named(&|b| b.identity.block_number = 131)),
            hash(45),
            allow,
            "it names Q",
        ),
        (
            "chain",
            Some(named(&|b| b.identity.chain_id = 1)),
            hash(45),
            allow,
            "it names Q",
        ),
        (
            "genesis",
            Some(named(&|b| b.identity.genesis_hash = hash(1))),
            hash(45),
            allow,
            "it names Q",
        ),
        (
            "unknown",
            Some(named(&|b| b.hash = hash(77))),
            hash(45),
            allow,
            "is not on the line",
        ),
        (
            "beside",
            Some(whole.clone()),
            side(37),
            allow,
            "is not on the line",
        ),
        (
            "too near",
            Some(whole.clone()),
            hash(37),
            allow,
            "is 7 below",
        ),
        (
            "node's chain",
            Some(whole.clone()),
            hash(45),
            refuse,
            "not on this chain",
        ),
    ];
    for (name, export, committed, check, why) in cases {
        let copy = |limit| {
            let dir = tempfile::tempdir().unwrap();
            for (path, bytes) in files(made.path()) {
                std::fs::write(dir.path().join(path.file_name().unwrap()), bytes).unwrap();
            }
            let line = Line::at(dir.path(), 45);
            match &export {
                Some(bytes) => std::fs::write(line.export(30), bytes).unwrap(),
                None => std::fs::remove_file(line.export(30)).unwrap(),
            }
            // A torn record too, which a start that goes on cuts off.
            let wal = wal_path(&line.path);
            let mut bytes = std::fs::read(&wal).unwrap();
            bytes.extend([9, 0]);
            std::fs::write(&wal, bytes).unwrap();
            let before = files(dir.path());
            let opened = line.open_with(limit, Some(committed), check);
            (opened, before, files(dir.path()))
        };
        let sound = why.is_empty();
        let (opened, _, _) = copy(100);
        let (store, start) = opened.unwrap();
        assert_eq!(start.from_export, sound, "{name}");
        assert_eq!(start.above, if sound { 15 } else { 45 }, "{name}");
        assert!(
            start.refused.iter().any(|said| said.contains(why)),
            "{name}: {start:?}"
        );
        let head = Line::at(made.path(), 45).root();
        assert_eq!(store.root_for(hash(45)).unwrap(), Some(head), "{name}");
        // Now with the origin out of reach.
        let (opened, before, after) = copy(35);
        match opened {
            Ok(_) => assert!(sound, "{name}"),
            Err(error) => {
                assert!(!sound, "{name}: {error}");
                assert!(error.to_string().contains(why), "{name}: {error}");
                assert!(before == after, "{name}: the directory changed");
            }
        }
    }
}

/// A node that lags has a committed head it has not run: the check is told so, and the
/// longest line stands in.
#[test]
fn a_committed_head_the_log_does_not_hold_is_told_to_the_check() {
    let dir = tempfile::tempdir().unwrap();
    let mut line = Line::at(dir.path(), 0);
    let (store, _) = line.open(100).unwrap();
    line.grow(&store, 45);
    drop(store);
    for (committed, known) in [
        (Some(hash(45)), true),
        (Some(hash(500)), false),
        (None, false),
    ] {
        let told = std::cell::Cell::new(None);
        let (_, start) = line
            .open_with(100, committed, &|_, known| {
                told.set(Some(known));
                Ok(())
            })
            .unwrap();
        assert!(start.from_export);
        assert_eq!(told.get(), Some(known));
    }
}

/// An export of a block the chain then left does not take the place of the sound one.
#[test]
fn the_kept_export_is_the_newest_on_the_line_of_the_new_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut line = Line::at(dir.path(), 0);
    let (store, _) = line.open(100).unwrap();
    line.grow(&store, 29);
    assert_eq!(line.heights(), [20, 10]);
    // Block 30 on a side line is exported, then the chain goes on from 29.
    let mut tree = Line::at(dir.path(), 29).tree;
    tree.apply_sorted_ops(operations(3)).unwrap();
    let left = B256::repeat_byte(0x99);
    store
        .compute_and_commit(hash(29), left, B256::from(tree.root()), operations(3))
        .unwrap();
    wait_for_export(&store);
    assert_eq!(line.heights(), [30, 20]);
    assert_eq!(exported_blocks(&line.path).unwrap()[0].hash, left);
    line.grow(&store, 10);
    assert_eq!(line.heights(), [30, 20]);
    line.grow(&store, 1);
    assert_eq!(line.heights(), [40, 20]);
}

/// A new export is too near the head for the next start: what an older one that does not
/// read just now, or is damaged behind its header, would have carried must still be there.
#[test]
fn an_export_removes_none_that_the_next_start_may_need() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let made = || {
        let dir = tempfile::tempdir().unwrap();
        let mut line = Line::at(dir.path(), 0);
        let (store, _) = line.open(100).unwrap();
        line.grow(&store, 39);
        assert_eq!(line.heights(), [30, 20]);
        (dir, line, store)
    };

    // Neither export opens while the next one is written.
    let (_dir, mut line, store) = made();
    let old = [line.export(30), line.export(20)];
    old.iter().for_each(|file| mode(file, 0o000));
    assert!(std::fs::File::open(&old[0]).is_err(), "not as root");
    line.grow(&store, 1);
    old.iter().for_each(|file| mode(file, 0o600));
    assert_eq!(line.heights(), [40, 30, 20]);

    // The directory takes a file but does not list.
    let (dir, mut line, store) = made();
    mode(dir.path(), 0o300);
    line.grow(&store, 1);
    mode(dir.path(), 0o700);
    assert_eq!(line.heights(), [40, 30, 20]);

    // The base of a run stays when the export above it turns out to be damaged.
    let (dir, line, store) = made();
    drop((line, store));
    let mut line = Line::at(dir.path(), 39);
    let (store, start) = line.open(100).unwrap();
    assert_eq!(start.base.hash, hash(30));
    line.grow(&store, 11);
    assert_eq!(line.heights(), [50, 40, 30]);
    drop(store);
    let mut bytes = std::fs::read(line.export(40)).unwrap();
    let middle = bytes.len() - 60;
    bytes[middle] ^= 1;
    std::fs::write(line.export(40), bytes).unwrap();
    let (_, start) = line.open(35).unwrap();
    assert_eq!((start.base.hash, start.above), (hash(30), 20));
}

/// A checkpoint path without a directory: the files are in the working directory, and
/// they are listed with one.
#[test]
fn bare_path_child() {
    let Some(dir) = std::env::var_os(BARE_DIR) else {
        return;
    };
    std::env::set_current_dir(dir).unwrap();
    let mut line = Line::at(Path::new(""), 0);
    let (store, _) = line.open(100).unwrap();
    line.grow(&store, 30);
    assert_eq!(line.heights(), [30, 20]);
    // A block beside 30 is exported under the same name.
    let mut tree = Line::at(Path::new(""), 29).tree;
    tree.apply_sorted_ops(operations(3)).unwrap();
    let beside = B256::repeat_byte(0x99);
    let root = B256::from(tree.root());
    store
        .compute_and_commit(hash(29), beside, root, operations(3))
        .unwrap();
    store.export_in_background();
    wait_for_export(&store);
    assert_eq!(line.heights(), [30, 20]);
    assert_eq!(exported_blocks(&line.path).unwrap()[0].hash, beside);
}

#[test]
fn an_export_beside_a_bare_checkpoint_path_stays() {
    let dir = tempfile::tempdir().unwrap();
    let run = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "qmdb_state_root::exports::tests::bare_path_child",
        ])
        .env(BARE_DIR, dir.path())
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stdout)
    );
}

/// The program before this one wrote one export, without its height in the name.
#[test]
fn the_export_of_the_program_before_is_taken() {
    let dir = tempfile::tempdir().unwrap();
    let mut line = Line::at(dir.path(), 0);
    let (store, _) = line.open(100).unwrap();
    line.grow(&store, 38);
    drop(store);
    std::fs::remove_file(line.export(20)).unwrap();
    let old = base_file_path(&rolling_checkpoint_path(&line.path));
    std::fs::rename(line.export(30), &old).unwrap();
    let (store, start) = line.open(20).unwrap();
    assert_eq!((start.from_export, start.above), (true, 8));
    line.grow(&store, 2);
    assert!(old.exists() && line.heights() == [40, 30]);
    line.grow(&store, 10);
    // It is the base of this run and goes in the next one.
    assert!(old.exists() && line.heights() == [50, 40, 30]);
    drop(store);
    let (store, start) = line.open(20).unwrap();
    assert_eq!((start.from_export, start.above), (true, 10));
    line.grow(&store, 10);
    assert!(!old.exists() && line.heights() == [60, 50, 40]);
}

/// Run by the test below in a process of its own, which ends inside an export.
#[test]
fn export_child() {
    let Some(dir) = std::env::var_os(CHILD_DIR) else {
        return;
    };
    let mut line = Line::at(Path::new(&dir), 45);
    let (store, _) = line.open(35).unwrap();
    line.grow(&store, 15);
    panic!("the export went through");
}

#[test]
fn a_kill_at_any_step_of_an_export_leaves_a_base_in_reach() {
    for step in ["unsynced", "synced", "renamed", "in_place", "removed"] {
        let dir = tempfile::tempdir().unwrap();
        let mut line = Line::at(dir.path(), 0);
        let (store, _) = line.open(100).unwrap();
        line.grow(&store, 45);
        drop(store);
        let run = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "qmdb_state_root::exports::tests::export_child"])
            .env(CHILD_DIR, dir.path())
            .env("N42_QUALIFICATION_ABORT_AT", format!("qmdb_export_{step}"))
            .output()
            .unwrap();
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&run.status),
            Some(6),
            "{step}: {}",
            String::from_utf8_lossy(&run.stdout)
        );
        let left: &[u64] = match step {
            "unsynced" | "synced" => &[40, 30],
            // The base of that run stays beside the two newest.
            "removed" => &[60, 50, 30],
            _ => &[50, 40, 30],
        };
        assert_eq!(line.heights(), left, "{step}");
        // The origin is out of reach: only an export carries this start.
        let head = if step == "removed" { 60 } else { 50 };
        let mut line = Line::at(dir.path(), head);
        let (store, start) = line.open(35).unwrap();
        let root = line.root();
        assert_eq!(store.root_for(hash(head)).unwrap(), Some(root), "{step}");
        assert_eq!(start.base.hash, hash(head - 10), "{step}");
        line.grow(&store, 25);
        assert_eq!(line.heights().len(), 3, "{step}");
        assert!(
            files(dir.path())
                .keys()
                .all(|file| file.extension().unwrap() != "tmp")
        );
    }
}

fn peak_rss_mib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|line| line.starts_with("VmHWM:"));
    let kib = line
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap();
    kib.parse::<u64>().unwrap() / 1024
}

/// A start on an export with a million blocks above it and as many below, 20 writes a
/// block. The first run (a new directory in `N42_TEST_EXPORT_BENCH`) writes the files,
/// the second measures, so the peak is the start's own.
#[test]
#[ignore = "a measurement, run twice"]
fn bench_start_on_an_export() {
    const BLOCKS: u64 = 1_000_000;
    let dir = PathBuf::from(std::env::var_os("N42_TEST_EXPORT_BENCH").unwrap());
    let line = Line::at(&dir, 0);
    let writes = |number: u64| {
        let mut operations = (0..20)
            .map(|n| QmdbOperation {
                key: blake3::hash(&((number * 20 + n) % 2_000_000).to_le_bytes()).into(),
                value: Some([number.to_be_bytes(); 8].concat()),
            })
            .collect::<Vec<_>>();
        operations.sort_by_key(|operation| operation.key);
        operations
    };
    let made = dir.join("made");
    if !made.exists() {
        let (store, _) = line.open(10).unwrap();
        let mut tree = line.origin_tree();
        let mut wal = std::io::BufWriter::new(open_wal_file(&wal_path(&line.path)).unwrap().file);
        for number in 1..=2 * BLOCKS {
            let operations = writes(number);
            tree.apply_sorted_ops(operations.clone()).unwrap();
            let block = StoredQmdbBlock {
                parent_hash: hash(number - 1),
                root: B256::from(tree.root()),
                operations,
            };
            let frame = store
                .encode_wal_frame(hash(number), &block)
                .unwrap()
                .unwrap();
            wal.write_all(&frame).unwrap();
            if number == BLOCKS {
                let base = QmdbBase {
                    identity: QmdbBaseIdentity {
                        block_number: 100 + number,
                        ..line.origin.identity
                    },
                    hash: hash(number),
                    root: block.root,
                };
                write_export(&line.path, &tree, &base, &[]).unwrap();
            }
        }
        wal.into_inner().unwrap().sync_all().unwrap();
        std::fs::write(made, []).unwrap();
        return;
    }
    let started = std::time::Instant::now();
    let (store, start) = line
        .open_with(4_194_304, Some(hash(2 * BLOCKS)), &|_, _| Ok(()))
        .unwrap();
    println!(
        "open: {:?}, {} blocks above the base (export: {}), peak {} MiB, {} live entries",
        started.elapsed(),
        start.above,
        start.from_export,
        peak_rss_mib(),
        store.tree_stats().unwrap().0
    );
}
