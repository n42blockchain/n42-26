//! The file of the verified commits that have no place yet, beside `committed_head.bin`:
//! the lock file holds one of them only. It is evidence, not a record of what this node
//! signed: a start goes on without one that is missing or cannot be read.

use n42_primitives::consensus::QuorumCertificate;
use std::io;
use std::path::{Path, PathBuf};

/// The file name, beside the divergence flag and the committed-head marker.
pub const WAITING_COMMITS_FILE: &str = "waiting_commits.bin";
const MAGIC: &[u8; 4] = b"N42W";

/// The most certificates in the file: two for each waiting commit and for the committed
/// head, and as many again for the start's sources.
pub const WAITING_COMMITS_KEPT: usize =
    4 * (crate::committed_head_resolver::PENDING_COMMITS_MAX + 1);

#[cfg(test)]
thread_local! {
    /// Writes of the file on this thread.
    pub(crate) static WRITES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The path in the directory of `beside`.
pub fn waiting_commits_path(beside: &Path) -> PathBuf {
    beside.with_file_name(WAITING_COMMITS_FILE)
}

/// Writes `"N42W" | blake3(payload) | payload`, `payload = bincode(Vec<CommitQC>)`;
/// durable when it returns.
pub(crate) fn write_waiting_commits(path: &Path, commits: &[QuorumCertificate]) -> io::Result<()> {
    use std::io::Write;
    #[cfg(test)]
    WRITES.with(|writes| writes.set(writes.get() + 1));
    let payload = bincode::serialize(commits).map_err(io::Error::other)?;
    let tmp = path.with_extension("bin.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(MAGIC)?;
    file.write_all(blake3::hash(&payload).as_bytes())?;
    file.write_all(&payload)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)?;
    n42_jmt::snapshot::sync_parent_directory(path)
}

/// The certificates in the file, unverified. None without a file.
pub fn load_waiting_commits(path: &Path) -> io::Result<Vec<QuorumCertificate>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let invalid = |why: String| io::Error::new(io::ErrorKind::InvalidData, why);
    let body = bytes
        .strip_prefix(MAGIC)
        .ok_or_else(|| invalid("bad magic".into()))?;
    let (checksum, payload) = body
        .split_at_checked(32)
        .ok_or_else(|| invalid("truncated".into()))?;
    if blake3::hash(payload).as_bytes() != checksum {
        return Err(invalid("checksum mismatch".into()));
    }
    let commits: Vec<QuorumCertificate> =
        bincode::deserialize(payload).map_err(|error| invalid(error.to_string()))?;
    if commits.len() > WAITING_COMMITS_KEPT {
        return Err(invalid(format!("{} certificates", commits.len())));
    }
    Ok(commits)
}

/// What a start takes from the file.
#[derive(Debug, Default)]
pub struct WaitingAtStart {
    pub commits: Vec<QuorumCertificate>,
    /// The file is there and was not read: before the first write it is read once more,
    /// and moved aside if that fails too.
    pub unread: bool,
}

/// Reads the file. One that cannot be read is an ERROR line and gives nothing.
pub fn waiting_commits_at_start(beside: &Path) -> WaitingAtStart {
    let path = waiting_commits_path(beside);
    match load_waiting_commits(&path) {
        Ok(commits) => WaitingAtStart {
            commits,
            unread: false,
        },
        Err(error) => {
            tracing::error!(
                target: "n42::cl::committed_head",
                path = %path.display(),
                kept_as = ?unread_name(&path),
                %error,
                "the file of the waiting commits (waiting_commits.bin) cannot be read: this \
                 start goes on without it. A commit that waited for its header is compared only \
                 when it comes again. The file is read once more before another is \
                 written, and renamed to `kept_as` if that fails too; keep it"
            );
            WaitingAtStart {
                commits: Vec::new(),
                unread: true,
            }
        }
    }
}

/// `waiting_commits.bin.unread`, or that with the first free number.
fn unread_name(path: &Path) -> Option<PathBuf> {
    (0..100)
        .map(|n| match n {
            0 => path.with_extension("bin.unread"),
            n => path.with_extension(format!("bin.unread.{n}")),
        })
        .find(|name| matches!(name.try_exists(), Ok(false)))
}

/// Moves a file that the start did not read out of the way, durably. On an error it may
/// not be overwritten.
pub(crate) fn move_unread_aside(path: &Path) -> io::Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    let to = unread_name(path).ok_or_else(|| io::Error::other("no free .unread name"))?;
    std::fs::rename(path, &to)?;
    n42_jmt::snapshot::sync_parent_directory(path)?;
    tracing::warn!(
        target: "n42::cl::committed_head",
        kept_as = %to.display(),
        "the unread file of the waiting commits was moved aside"
    );
    Ok(())
}
