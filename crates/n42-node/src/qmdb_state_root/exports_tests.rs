use super::*;
use alloy_primitives::U256;
use std::collections::{BTreeMap, BTreeSet};

const EVERY: u64 = 10;
const CHILD_DIR: &str = "N42_TEST_EXPORT_CHILD";
const BARE_DIR: &str = "N42_TEST_EXPORT_BARE";
const CUT_DIR: &str = "N42_TEST_EXPORT_CUT";
const LINK_DIR: &str = "N42_TEST_EXPORT_LINK";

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

    fn commit(&mut self, store: &Gov5QmdbStateRootStore) {
        self.height += 1;
        let operations = operations(self.height);
        self.tree.apply_sorted_ops(operations.clone()).unwrap();
        let (parent, root) = (hash(self.height - 1), self.root());
        let committed = store.compute_and_commit(parent, hash(self.height), root, operations);
        assert_eq!(committed.unwrap(), root);
    }

    fn grow(&mut self, store: &Gov5QmdbStateRootStore, blocks: u64) {
        for _ in 0..blocks {
            self.commit(store);
            wait_for_export(store);
        }
    }

    /// Every export, read back, is the state of the block it names.
    fn exports_are_sound(&self, dir: &Path) {
        for height in self.heights() {
            let (mut tree, header) =
                Gov5QmdbStateRootStore::read_base_file(&self.export(height)).unwrap();
            let root = Line::at(dir, height).root();
            assert_eq!(B256::from(header.block_hash), hash(height));
            assert_eq!(B256::from(header.root), root);
            assert_eq!(B256::from(tree.root()), root);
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
        // The newest, the two below it and the one the log begins at, at most.
        assert!(line.heights().len() <= 4);
    }
    assert!(last >= 70);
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
    let error = line.open(200).unwrap_err();
    assert!(
        matches!(&error, Gov5QmdbStateRootError::NoBaseOfCutLog { refused, .. } if refused == "there is none"),
        "{error}"
    );
    assert!(files(dir.path()) == before);
}

/// A log without an export ends at the limit, and the origin carries it where it fits.
#[test]
fn without_an_export_the_origin_carries_the_log_up_to_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let mut line = Line::at(dir.path(), 0);
    let (mut store, _) = line.open(200).unwrap();
    store.rebase_every = 1_000;
    line.grow(&store, 100);
    drop(store);
    let before = files(dir.path());
    let error = line.open(30).unwrap_err();
    assert!(matches!(
        &error,
        Gov5QmdbStateRootError::NoBaseInReach { .. }
    ));
    assert!(
        error
            .to_string()
            .contains("no export of the tree can be the base: there is none")
    );
    assert!(files(dir.path()) == before);
    // One block above the limit can stand in a log, and none can follow it.
    assert!(line.open(line.height as usize - 1).is_err());
    let (store, start) = line.open(line.height as usize).unwrap();
    assert_eq!(start.room, 1);
    drop(store);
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
    assert_eq!(line.heights(), [40, 30, 20]);
    // One export is left that a start can take.
    std::fs::remove_file(line.export(20)).unwrap();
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
    assert_eq!(line.heights(), [30, 20, 10]);
    assert_eq!(exported_blocks(&line.path).unwrap()[0].hash, left);
    line.grow(&store, 10);
    assert_eq!(line.heights(), [30, 20, 10]);
    line.grow(&store, 1);
    assert_eq!(line.heights(), [40, 20, 10]);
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
        assert_eq!(line.heights(), [30, 20, 10]);
        (dir, line, store)
    };

    // Neither export opens while the next one is written.
    let (_dir, mut line, store) = made();
    let old = [line.export(30), line.export(20)];
    old.iter().for_each(|file| mode(file, 0o000));
    assert!(std::fs::File::open(&old[0]).is_err(), "not as root");
    line.grow(&store, 1);
    old.iter().for_each(|file| mode(file, 0o600));
    assert_eq!(line.heights(), [40, 30, 20, 10]);

    // The directory takes a file but does not list.
    let (dir, mut line, store) = made();
    mode(dir.path(), 0o300);
    line.grow(&store, 1);
    mode(dir.path(), 0o700);
    assert_eq!(line.heights(), [40, 30, 20, 10]);

    // The base of a run stays when the export above it turns out to be damaged.
    let (dir, line, store) = made();
    drop((line, store));
    let mut line = Line::at(dir.path(), 39);
    let (store, start) = line.open(100).unwrap();
    assert_eq!(start.base.hash, hash(30));
    line.grow(&store, 11);
    assert_eq!(line.heights(), [50, 40, 30, 20]);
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
    assert_eq!(line.heights(), [30, 20, 10]);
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
    assert_eq!(line.heights(), [30, 20, 10]);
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
    // The start cut the log down to block 10, so that export stays.
    line.grow(&store, 2);
    assert!(old.exists() && line.heights() == [40, 30, 10]);
    line.grow(&store, 10);
    assert!(old.exists() && line.heights() == [50, 40, 30, 10]);
    drop(store);
    // Now the log begins at the old file's block, and one start later no more.
    let (store, start) = line.open(20).unwrap();
    assert_eq!((start.from_export, start.above), (true, 10));
    line.grow(&store, 10);
    assert!(old.exists() && line.heights() == [60, 50, 40, 30]);
    drop(store);
    let (store, _) = line.open(20).unwrap();
    line.grow(&store, 10);
    assert!(!old.exists() && line.heights() == [70, 60, 50, 40]);
}

/// The copy comes some blocks after the commit that asked for it: the file is of the
/// block the tree stands at then, and nothing a start needs is gone.
#[test]
fn a_late_export_is_of_one_block_and_leaves_a_base_in_reach() {
    static ASKED: AtomicU64 = AtomicU64::new(0);
    static LET_GO: AtomicU64 = AtomicU64::new(0);
    let dir = tempfile::tempdir().unwrap();
    let mut line = Line::at(dir.path(), 0);
    let (mut store, _) = line.open(200).unwrap();
    store.export_step = |step| {
        if step == "uncopied" {
            let asked = ASKED.fetch_add(1, Ordering::AcqRel) + 1;
            while LET_GO.load(Ordering::Acquire) < asked {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    };
    let mut exported = Vec::new();
    for round in 1..=6 {
        while !store.rebase_in_flight.load(Ordering::Acquire) {
            line.commit(&store);
        }
        // More than the distance of two exports: a second one is not begun.
        (0..13).for_each(|_| line.commit(&store));
        assert_eq!(line.heights(), exported[..exported.len().min(3)]);
        exported.insert(0, line.height);
        LET_GO.store(round, Ordering::Release);
        wait_for_export(&store);
        assert_eq!(ASKED.load(Ordering::Acquire), round);
        line.exports_are_sound(dir.path());
    }
    drop(store);
    // The newest is at the head, too near for a start: the one before carries it.
    let (store, start) = line.open(50).unwrap();
    assert_eq!(start.base.hash, hash(exported[1]));
    let root = line.root();
    assert_eq!(store.root_for(hash(line.height)).unwrap(), Some(root));
}

/// Commits that never wait for an export, and the exports that run beside them.
#[test]
fn commits_go_on_while_exports_run() {
    let dir = tempfile::tempdir().unwrap();
    let mut line = Line::at(dir.path(), 0);
    let (store, _) = line.open(1_000_000).unwrap();
    let (mut exported, mut beside) = (BTreeSet::new(), 0);
    while exported.len() < 6 {
        line.commit(&store);
        if store.rebase_in_flight.load(Ordering::Acquire) {
            beside += 1;
        } else if let Some(newest) = line.heights().first()
            && exported.insert(*newest)
        {
            line.exports_are_sound(dir.path());
        }
    }
    assert!(beside > 6, "{beside} commits beside six exports");
    assert_eq!(line.heights().len(), 3);
}

/// A block that comes during the copy waits for its end and is committed.
#[test]
fn a_commit_during_the_copy_waits() {
    static COPYING: AtomicBool = AtomicBool::new(false);
    static COPIED: AtomicBool = AtomicBool::new(false);
    let dir = tempfile::tempdir().unwrap();
    let mut line = Line::at(dir.path(), 0);
    let (mut store, _) = line.open(100).unwrap();
    store.export_step = |step| {
        if step == "copying" {
            COPYING.store(true, Ordering::Release);
            std::thread::sleep(std::time::Duration::from_millis(300));
            COPIED.store(true, Ordering::Release);
        }
    };
    (0..10).for_each(|_| line.commit(&store));
    while !COPYING.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    line.commit(&store);
    assert!(COPIED.load(Ordering::Acquire));
    wait_for_export(&store);
    assert_eq!(line.heights(), [10]);
    line.exports_are_sound(dir.path());
}

/// A panic ends one export: blocks are committed as before and the next export comes.
#[test]
fn a_panic_in_an_export_leaves_the_store_usable() {
    let panics: [fn(&str); 2] = [
        |step| assert_ne!(step, "uncopied"),
        |step| assert_ne!(step, "copying"),
    ];
    for panics in panics {
        let dir = tempfile::tempdir().unwrap();
        let mut line = Line::at(dir.path(), 0);
        let (mut store, _) = line.open(100).unwrap();
        store.export_step = panics;
        line.grow(&store, 15);
        assert!(line.heights().is_empty());
        store.export_step = |_| ();
        line.grow(&store, 10);
        assert_eq!(line.heights().len(), 1);
        line.exports_are_sound(dir.path());
    }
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
    for step in [
        "uncopied", "unsynced", "synced", "renamed", "in_place", "removed",
    ] {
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
            "uncopied" | "unsynced" | "synced" => &[40, 30, 20],
            // The one the log begins at stays beside the three newest.
            "removed" => &[60, 50, 40, 20],
            _ => &[50, 40, 30, 20],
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
        assert_eq!(line.heights().len(), 4, "{step}");
        assert!(
            files(dir.path())
                .keys()
                .all(|file| file.extension().unwrap() != "tmp")
        );
    }
}

/// A directory with 45 blocks and the exports 40, 30 and 20. The first is too near the
/// head, so a start stands on 30 and cuts the log down to 20.
fn grown(dir: &Path) -> Line {
    let mut line = Line::at(dir, 0);
    let (store, _) = line.open(100).unwrap();
    // A block that leaves the chain below the cut, and one above it.
    line.grow(&store, 15);
    beside(&line, &store);
    line.grow(&store, 20);
    beside(&line, &store);
    line.grow(&store, 10);
    assert_eq!(line.heights(), [40, 30, 20]);
    line
}

/// Commits a block beside the next one, `!hash` of it.
fn beside(line: &Line, store: &Gov5QmdbStateRootStore) {
    let mut tree = QmdbCompatTree::new();
    tree.set([0xff; 32], vec![1]);
    for number in 1..=line.height {
        tree.apply_sorted_ops(operations(number)).unwrap();
    }
    tree.apply_sorted_ops(operations(3)).unwrap();
    let (parent, root) = (hash(line.height), B256::from(tree.root()));
    store
        .compute_and_commit(parent, !hash(line.height + 1), root, operations(3))
        .unwrap();
}

fn damage(file: &Path) {
    let mut bytes = std::fs::read(file).unwrap();
    let middle = bytes.len() - 60;
    bytes[middle] ^= 1;
    std::fs::write(file, bytes).unwrap();
}

fn log_and_checkpoint(line: &Line) -> (Vec<u8>, Vec<u8>) {
    let read = |path: &Path| std::fs::read(path).unwrap();
    (read(&wal_path(&line.path)), read(&line.path))
}

/// The blocks in the log, and the number the checkpoint says it begins at.
fn logged(line: &Line) -> (HashSet<B256>, Option<u64>) {
    let stored = read_stored_blocks(&line.path).unwrap().unwrap();
    (stored.blocks.into_keys().collect(), stored.cut_at)
}

/// What a cut down to block 20 leaves: 21 to 45 and the block beside 36.
fn kept_blocks() -> HashSet<B256> {
    (21..=45).map(hash).chain([!hash(36)]).collect()
}

#[test]
fn a_start_with_two_sound_exports_cuts_the_log_down_to_the_older() {
    let dir = tempfile::tempdir().unwrap();
    let mut line = grown(dir.path());
    assert_eq!(logged(&line).0.len(), 47);
    let whole = log_and_checkpoint(&line).0;
    let (store, start) = line.open(100).unwrap();
    assert_eq!((start.base.hash, start.above), (hash(30), 15));
    assert_eq!(logged(&line), (kept_blocks(), Some(120)));
    // A program before the cut reads the version first and refuses.
    let (cut, checkpoint) = log_and_checkpoint(&line);
    assert!(checkpoint.starts_with(&3u32.to_le_bytes()) && whole.ends_with(&cut));
    // Records are found where they are now: a move below the undo reads them.
    let head = line.root();
    let at = |height| B256::from(Line::at(dir.path(), height).tree.root());
    for height in [31, 45, 30, 36] {
        let snapshot = store.snapshot_for(hash(height)).unwrap().unwrap();
        let tree = QmdbCompatTree::from_snapshot(&snapshot).unwrap();
        assert_eq!(B256::from(tree.root()), at(height), "{height}");
    }
    assert_eq!(store.root_for(hash(45)).unwrap(), Some(head));
    assert!(store.root_for(!hash(36)).unwrap().is_some());
    drop(store);

    // Nothing is left to cut: the next start changes neither file.
    let before = log_and_checkpoint(&line);
    let (store, start) = line.open(100).unwrap();
    assert_eq!((start.base.hash, start.above), (hash(30), 15));
    assert!(log_and_checkpoint(&line) == before);
    line.grow(&store, 25);
    assert_eq!(line.heights(), [70, 60, 50, 20]);
    drop(store);

    // And the one after it cuts again.
    let (store, start) = line.open(100).unwrap();
    assert_eq!(start.base.hash, hash(60));
    let (blocks, from) = logged(&line);
    assert_eq!((blocks, from), ((51..=70).map(hash).collect(), Some(150)));
    line.grow(&store, 1);
}

#[test]
fn the_log_stays_whole_without_a_second_sound_export_or_a_committed_head() {
    type Change = fn(&Line);
    let cases: [(&str, Change, Option<B256>); 4] = [
        ("damaged", |line| damage(&line.export(20)), Some(hash(45))),
        (
            "missing",
            |line| std::fs::remove_file(line.export(20)).unwrap(),
            Some(hash(45)),
        ),
        ("no commit", |_| (), None),
        ("a commit not in the log", |_| (), Some(hash(500))),
    ];
    for (name, change, committed) in cases {
        let dir = tempfile::tempdir().unwrap();
        let mut line = grown(dir.path());
        change(&line);
        let before = log_and_checkpoint(&line);
        let (store, start) = line.open_with(100, committed, &|_, _| Ok(())).unwrap();
        assert_eq!(start.base.hash, hash(30), "{name}");
        assert!(log_and_checkpoint(&line) == before, "{name}");
        line.grow(&store, 1);
    }
}

/// After the cut any one export that is sound carries a start; with none the start ends
/// and changes nothing.
#[test]
fn a_cut_log_opens_on_any_sound_export() {
    for (damaged, base) in [
        (vec![20], Some(30)),
        (vec![30], Some(20)),
        (vec![40, 30], Some(20)),
        (vec![40, 30, 20], None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut line = grown(dir.path());
        drop(line.open(100).unwrap());
        damaged.iter().for_each(|at| damage(&line.export(*at)));
        let before = files(dir.path());
        match (line.open(100), base) {
            (Ok((store, start)), Some(base)) => {
                assert_eq!(start.base.hash, hash(base), "{damaged:?}");
                let head = line.root();
                assert_eq!(store.root_for(hash(45)).unwrap(), Some(head));
                line.grow(&store, 10);
            }
            (Err(Gov5QmdbStateRootError::NoBaseOfCutLog { number, refused }), None) => {
                assert_eq!(number, 120);
                assert!(refused.contains("block 130") && refused.contains("block 120"));
                assert!(files(dir.path()) == before);
            }
            (opened, _) => panic!("{damaged:?}: {:?}", opened.err()),
        }
    }
}

/// A disk that is full while the new log or the new checkpoint is written.
#[test]
fn a_cut_that_cannot_be_written_leaves_the_log_and_the_start_goes_on() {
    for full in ["wal.tmp", "tmp"] {
        let dir = tempfile::tempdir().unwrap();
        let mut line = grown(dir.path());
        let before = log_and_checkpoint(&line);
        let tmp = line.path.with_extension(full);
        std::os::unix::fs::symlink("/dev/full", &tmp).unwrap();
        let (store, start) = line.open(100).unwrap();
        assert_eq!(start.base.hash, hash(30), "{full}");
        assert!(log_and_checkpoint(&line) == before, "{full}");
        assert!(!line.path.with_extension("wal.tmp").exists(), "{full}");
        line.grow(&store, 16);
        // Whichever base the checkpoint names, its export is there.
        assert_eq!(line.heights(), [60, 50, 40, 30, 20], "{full}");
        drop(store);
        let _ = std::fs::remove_file(&tmp);
        drop(line.open(100).unwrap());
        assert_eq!(logged(&line).1, Some(140), "{full}");
    }
}

/// Run by the test below in a process of its own, which ends inside the cut.
#[test]
fn cut_child() {
    let Some(dir) = std::env::var_os(CUT_DIR) else {
        return;
    };
    let _ = Line::at(Path::new(&dir), 45).open(100);
    panic!("the cut went through");
}

#[test]
fn a_kill_at_any_step_of_a_cut_leaves_a_log_that_opens() {
    for step in ["unsynced", "synced", "named", "renamed"] {
        let dir = tempfile::tempdir().unwrap();
        let mut line = grown(dir.path());
        let whole = log_and_checkpoint(&line);
        let run = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "qmdb_state_root::exports::tests::cut_child"])
            .env(CUT_DIR, dir.path())
            .env("N42_QUALIFICATION_ABORT_AT", format!("qmdb_cut_{step}"))
            .output()
            .unwrap();
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&run.status),
            Some(6),
            "{step}: {}",
            String::from_utf8_lossy(&run.stdout)
        );
        let left = log_and_checkpoint(&line);
        assert_eq!(left.0 == whole.0, step != "renamed", "{step}");
        assert_eq!(
            left.1 == whole.1,
            matches!(step, "unsynced" | "synced"),
            "{step}"
        );
        // Also where the start after the kill finds no second export: the log stays as
        // the kill left it.
        if step == "named" {
            damage(&line.export(20));
            drop(line.open(100).unwrap());
            assert!(log_and_checkpoint(&line) == left);
            damage(&line.export(20));
        }
        let (store, start) = line.open(100).unwrap();
        assert_eq!(start.base.hash, hash(30), "{step}");
        assert_eq!(logged(&line), (kept_blocks(), Some(120)), "{step}");
        let head = line.root();
        assert_eq!(store.root_for(hash(45)).unwrap(), Some(head), "{step}");
        line.grow(&store, 10);
        assert!(!line.path.with_extension("wal.tmp").exists(), "{step}");
    }
}

fn replay_base(line: &Line) -> PathBuf {
    let mut anchor = line.path.clone().into_os_string();
    anchor.push(".replay");
    base_file_path(Path::new(&anchor))
}

fn inode(path: &Path) -> u64 {
    std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(path).unwrap())
}

/// The replay base is the export's own file. It stays whole when the export's name goes,
/// and no later start or export writes into the file the two names share.
#[test]
fn the_replay_base_is_a_second_name_of_the_base() {
    let dir = tempfile::tempdir().unwrap();
    let mut line = grown(dir.path());
    let (replay, link) = (
        replay_base(&line),
        replay_base(&line).with_extension("qmdb.link"),
    );
    let whole = std::fs::read(line.export(30)).unwrap();
    // The second start finds the name it is to make on the same file already.
    for _ in 0..2 {
        drop(line.open(100).unwrap());
        assert_eq!(inode(&replay), inode(&line.export(30)));
        assert!(!link.exists());
    }
    let (store, _) = line.open(100).unwrap();
    line.grow(&store, 25);
    assert!(!line.export(30).exists());
    assert!(std::fs::read(&replay).unwrap() == whole);
    // The base has no undo record: this move loads the file.
    let snapshot = store.snapshot_for(hash(30)).unwrap().unwrap();
    let tree = QmdbCompatTree::from_snapshot(&snapshot).unwrap();
    assert_eq!(
        B256::from(tree.root()),
        B256::from(Line::at(dir.path(), 30).tree.root())
    );
    assert_eq!(store.load_replay_base().unwrap().root(), tree.root());
    drop(store);
    let (_, start) = line.open(100).unwrap();
    assert_eq!(inode(&replay), inode(&line.export(60)));
    assert_eq!(start.base.hash, hash(60));
}

/// Where a second name cannot be made the tree is written, as it was before.
#[test]
fn a_replay_base_that_cannot_be_linked_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let mut line = grown(dir.path());
    let replay = replay_base(&line);
    // A directory in the way of the name in between.
    let link = replay.with_extension("qmdb.link");
    std::fs::create_dir(&link).unwrap();
    std::fs::write(link.join("in the way"), []).unwrap();
    let (store, start) = line.open(100).unwrap();
    assert_eq!(start.base.hash, hash(30));
    assert_ne!(inode(&replay), inode(&line.export(30)));
    let root = B256::from(store.load_replay_base().unwrap().root());
    assert_eq!(root, start.base.root);
    line.grow(&store, 10);
}

/// Run by the test below in a process of its own, which ends inside the link.
#[test]
fn link_child() {
    let Some(dir) = std::env::var_os(LINK_DIR) else {
        return;
    };
    let _ = Line::at(Path::new(&dir), 45).open(100);
    panic!("the link went through");
}

#[test]
fn a_kill_between_link_and_rename_harms_no_base() {
    for step in ["linked", "renamed"] {
        let dir = tempfile::tempdir().unwrap();
        let mut line = grown(dir.path());
        let whole = std::fs::read(line.export(30)).unwrap();
        let run = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "qmdb_state_root::exports::tests::link_child"])
            .env(LINK_DIR, dir.path())
            .env("N42_QUALIFICATION_ABORT_AT", format!("qmdb_replay_{step}"))
            .output()
            .unwrap();
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&run.status),
            Some(6),
            "{step}: {}",
            String::from_utf8_lossy(&run.stdout)
        );
        let link = replay_base(&line).with_extension("qmdb.link");
        assert_eq!(link.exists(), step == "linked");
        // A start that takes another base first, then one on this base again.
        std::fs::rename(line.export(30), dir.path().join("aside")).unwrap();
        let (store, start) = line.open(100).unwrap();
        assert_eq!(start.base.hash, hash(20), "{step}");
        drop(store);
        std::fs::rename(dir.path().join("aside"), line.export(30)).unwrap();
        assert!(std::fs::read(line.export(30)).unwrap() == whole, "{step}");
        let (store, start) = line.open(100).unwrap();
        assert_eq!(start.base.hash, hash(30), "{step}");
        assert!(!link.exists(), "{step}");
        line.grow(&store, 10);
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

/// A start on an export 24,000 blocks below the end of a log of 84,000 blocks, 400 writes a
/// block. The first run (a new directory in `N42_TEST_EXPORT_BENCH`) writes the files,
/// the second measures, so the peak is the start's own.
#[test]
#[ignore = "a measurement, run twice"]
fn bench_start_on_an_export() {
    const BLOCKS: u64 = 84_000;
    const EXPORTS: [u64; 2] = [40_000, 60_000];
    let dir = PathBuf::from(std::env::var_os("N42_TEST_EXPORT_BENCH").unwrap());
    let line = Line::at(&dir, 0);
    let writes = |number: u64| {
        let mut operations = (0..400)
            .map(|n| QmdbOperation {
                key: blake3::hash(&((number * 400 + n) % 2_000_000).to_le_bytes()).into(),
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
        for number in 1..=BLOCKS {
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
            if EXPORTS.contains(&number) {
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
        .open_with(4_194_304, Some(hash(BLOCKS)), &|_, _| Ok(()))
        .unwrap();
    println!(
        "open: {:?}, log {} MB, {} blocks above the base (export: {}), peak {} MiB, {} live entries",
        started.elapsed(),
        std::fs::metadata(wal_path(&line.path)).unwrap().len() / 1_000_000,
        start.above,
        start.from_export,
        peak_rss_mib(),
        store.tree_stats().unwrap().0
    );
}
