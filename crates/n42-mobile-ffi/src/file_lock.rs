//! Exclusive advisory file lock for the signed-height record.
//!
//! `flock(2)` is called through `libc` instead of `std::fs::File::try_lock`:
//! std implements that method for Linux, the BSDs and Apple targets, but not
//! for `target_os = "android"`, where it always returns `Unsupported`. Bionic
//! has `flock`, so the direct call works on every unix target the SDK ships on.
//!
//! This file depends only on `std` and `libc`.

use std::fs::File;
use std::io;

/// Tries to take an exclusive lock on `file` without blocking.
///
/// Returns `Ok(false)` when another open file description holds the lock.
/// Any other failure (for example a filesystem without lock support) is an
/// error, and the caller fails closed.
#[cfg(unix)]
pub(crate) fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    loop {
        // SAFETY: the descriptor is open for as long as `file` is borrowed.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        match e.kind() {
            io::ErrorKind::WouldBlock => return Ok(false),
            io::ErrorKind::Interrupted => continue,
            _ => return Err(e),
        }
    }
}

/// Releases the lock taken by [`try_lock_exclusive`].
#[cfg(unix)]
pub(crate) fn unlock(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    loop {
        // SAFETY: the descriptor is open for as long as `file` is borrowed.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// No lock is available: the persistent record cannot be opened.
#[cfg(not(unix))]
pub(crate) fn try_lock_exclusive(_file: &File) -> io::Result<bool> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "no file lock on this platform",
    ))
}

#[cfg(not(unix))]
pub(crate) fn unlock(_file: &File) -> io::Result<()> {
    Ok(())
}
