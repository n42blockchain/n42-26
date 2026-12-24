//! One process per consensus directory.
//!
//! The vote log, the durable lock and the snapshot in `N42_DATA_DIR` are the
//! record of what this node's key signed. reth's own lock covers `--datadir`,
//! which is a different directory. An exclusive `flock` on the directory itself
//! and on a file beside the vote log lets one process at a time use the record.
//! A file that is deleted or replaced while the process runs lets nobody in: the
//! lock on the directory stays.

use std::{
    fs::{File, OpenOptions, TryLockError},
    io,
    os::unix::fs::MetadataExt,
    path::Path,
};

/// The locked file in the consensus directory. Its content means nothing: the
/// kernel holds the lock, and lets go of it when the process ends, however it
/// ends. The file stays.
pub const LOCK_FILE: &str = "process.lock";

/// The locks on a consensus directory, held as long as this value lives.
#[derive(Debug)]
pub struct Held {
    _directory: File,
    _file: File,
}

/// Takes the consensus directory for the rest of this process's life.
///
/// The handles are never closed on purpose, so no owner has to outlive the
/// record's users. Call before anything in the directory is read or written.
pub fn hold_for_process_life(data_dir: &Path) -> io::Result<()> {
    std::mem::forget(take(data_dir)?);
    Ok(())
}

/// Makes the directory entries on the way to `dir` durable: a directory that was just
/// created is lost with everything in it if the power goes before the one above it is
/// synced. All of them on this filesystem (a mount point is not made here), and at
/// every call, since an earlier start may have been stopped between creating and
/// syncing. One that this user may not open for reading is passed over with a WARN line.
pub fn sync_directories_above(dir: &Path) -> io::Result<()> {
    sync_above(dir, |above| File::open(above)?.sync_all())
}

fn sync_above(dir: &Path, sync: impl Fn(&Path) -> io::Result<()>) -> io::Result<()> {
    // The real path: what a link names is created below the target.
    let dir = std::fs::canonicalize(dir)?;
    let device = std::fs::metadata(&dir)?.dev();
    for above in dir.ancestors().skip(1) {
        if std::fs::metadata(above)?.dev() != device {
            break;
        }
        match sync(above) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                tracing::warn!(
                    target: "n42::cl::vote_log",
                    directory = %above.display(),
                    "a directory above cannot be opened and is not synced: if this node just \
                     created the one below it, sync the disk once"
                );
            }
            Err(e) => {
                let what = format!("cannot sync the directory {}: {e}", above.display());
                return Err(io::Error::new(e.kind(), what));
            }
            Ok(()) => {}
        }
    }
    Ok(())
}

/// Takes the consensus directory for a tool that writes there and ends: the
/// lock lasts as long as the returned value lives.
pub fn take(data_dir: &Path) -> io::Result<Held> {
    std::fs::create_dir_all(data_dir)?;
    // Before anything is written there, so before anything is signed.
    sync_directories_above(data_dir)?;
    let path = data_dir.join(LOCK_FILE);
    let failed = |kind, what: String| {
        io::Error::new(
            kind,
            format!("the consensus directory {}: {what}", data_dir.display()),
        )
    };
    let lock = |file: &File, name: &str| match file.try_lock() {
        Ok(()) => Ok(()),
        Err(TryLockError::WouldBlock) => Err(failed(
            io::ErrorKind::WouldBlock,
            "another running process uses it. One process per consensus directory \
             (N42_DATA_DIR), whatever the other directories and ports are. Stop that \
             process first; there is no file to delete."
                .into(),
        )),
        Err(TryLockError::Error(e)) => Err(failed(
            e.kind(),
            format!(
                "cannot lock {name}: {e}. The directory must lie on a filesystem with file locks."
            ),
        )),
    };
    let directory = File::open(data_dir)
        .map_err(|e| failed(e.kind(), format!("cannot open the directory: {e}")))?;
    lock(&directory, "the directory")?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| failed(e.kind(), format!("cannot open {LOCK_FILE}: {e}")))?;
    lock(&file, LOCK_FILE)?;
    Ok(Held {
        _directory: directory,
        _file: file,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        process::{Child, Command, Stdio},
        time::Duration,
    };

    const CHILD_DIR: &str = "N42_TEST_DIR_LOCK_CHILD";

    /// Not a test by itself: the process the tests below start.
    #[test]
    fn child_holds_the_directory() {
        let Some(dir) = std::env::var_os(CHILD_DIR) else {
            return;
        };
        hold_for_process_life(Path::new(&dir)).unwrap();
        println!("\nheld");
        std::thread::sleep(Duration::from_secs(60));
    }

    fn holder(dir: &Path) -> Child {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "dir_lock::tests::child_holds_the_directory",
                "--nocapture",
            ])
            .env(CHILD_DIR, dir)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let lines = BufReader::new(child.stdout.as_mut().unwrap()).lines();
        assert!(
            lines.map_while(Result::ok).any(|line| line == "held"),
            "the child has no lock"
        );
        child
    }

    #[test]
    fn a_second_process_is_refused_until_the_first_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = holder(dir.path());
        // The call that took the lock has returned long ago: nothing in the
        // first process owns the handle, and the lock is still there.
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(300));
            let refused = take(dir.path()).unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::WouldBlock);
            assert!(
                refused.to_string().contains("another running process"),
                "{refused}"
            );
        }
        // Another directory is free.
        take(tempfile::tempdir().unwrap().path()).unwrap();

        // SIGKILL: the file stays, and the next start takes it at once.
        first.kill().unwrap();
        first.wait().unwrap();
        assert!(dir.path().join(LOCK_FILE).exists());
        take(dir.path()).unwrap();
    }

    /// The lock file is deleted, and then another one put in its place, while the
    /// first process runs. The file alone would let a second one in.
    #[test]
    fn a_deleted_or_replaced_lock_file_lets_nobody_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOCK_FILE);
        let mut first = holder(dir.path());
        for replace in [false, true] {
            std::fs::remove_file(&path).unwrap();
            if replace {
                std::fs::write(&path, b"").unwrap();
            }
            let refused = take(dir.path()).unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::WouldBlock, "{refused}");
            // The refused start has touched nothing.
            assert_eq!(path.exists(), replace);
            std::fs::write(&path, b"").unwrap();
        }
        first.kill().unwrap();
        first.wait().unwrap();
        take(dir.path()).unwrap();
    }

    /// A process that locks the file alone keeps this one out.
    #[test]
    fn a_holder_of_the_file_alone_is_respected() {
        let dir = tempfile::tempdir().unwrap();
        let file = File::create(dir.path().join(LOCK_FILE)).unwrap();
        file.try_lock().unwrap();
        let refused = take(dir.path()).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn every_directory_above_is_synced_and_a_failure_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("a/b/consensus");
        std::fs::create_dir_all(&data_dir).unwrap();
        let synced = std::cell::RefCell::new(Vec::new());
        sync_above(&data_dir, |above| {
            synced.borrow_mut().push(above.to_owned());
            Ok(())
        })
        .unwrap();
        let synced = synced.into_inner();
        let real = std::fs::canonicalize(dir.path()).unwrap();
        assert_eq!(synced[0], real.join("a/b"));
        assert_eq!(synced[1], real.join("a"));
        assert_eq!(synced[2], real);
        for bad in &synced {
            let fail = |kind: io::ErrorKind| {
                sync_above(&data_dir, |above| match above == bad {
                    true => Err(kind.into()),
                    false => Ok(()),
                })
            };
            assert!(fail(io::ErrorKind::Other).is_err());
            fail(io::ErrorKind::PermissionDenied).unwrap();
        }
        // The real call, on directories that `take` makes.
        let made = dir.path().join("c/d/consensus");
        drop(take(&made).unwrap());
        assert!(made.join(LOCK_FILE).exists());
        let source = include_str!("dir_lock.rs");
        let body = &source[source.find("pub fn take(").unwrap()..];
        let synced = body.find("sync_directories_above(data_dir)?;").unwrap();
        assert!(synced < body.find("data_dir.join(LOCK_FILE)").unwrap());
    }

    /// The directories above the target of a link, and none on another filesystem.
    #[test]
    fn the_real_directories_of_one_filesystem_are_synced() {
        let above = |dir: &Path| {
            let synced = std::cell::RefCell::new(Vec::new());
            sync_above(dir, |above| {
                synced.borrow_mut().push(above.to_owned());
                Ok(())
            })
            .unwrap();
            synced.into_inner()
        };
        let dir = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap().join("a/b");
        std::fs::create_dir_all(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(above(&link), above(&real));
        assert_eq!(above(&link)[0], real.parent().unwrap());
        // `/proc` is a mount point.
        assert_eq!(above(Path::new("/proc/self")), [Path::new("/proc")]);
    }

    #[test]
    fn a_directory_that_does_not_exist_yet_is_made_and_held() {
        let dir = tempfile::tempdir().unwrap();
        let new = dir.path().join("a/consensus");
        let _held = take(&new).unwrap();
        // Not tried here: taking it again after a drop. A child that another
        // test starts at that moment has a copy of the handle until it execs.
        assert_eq!(take(&new).unwrap_err().kind(), io::ErrorKind::WouldBlock);
    }
}
