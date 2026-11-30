//! Secret files: the validator BLS key, the P2P key, the encrypted keystore
//! and its password.
//!
//! A secret file is read only when it is a regular file that only the node's
//! own user can access: no group or other permission bits (mode 0600 or
//! 0400) and owned by the effective uid of the process. The file is opened
//! first and checked through its open handle, so the checked file is the one
//! that is read.

use std::io::Read;
use std::path::Path;

/// The effective uid of this process.
#[cfg(unix)]
pub(crate) fn effective_uid() -> u32 {
    // SAFETY: geteuid takes no arguments, cannot fail and touches no memory.
    unsafe { libc::geteuid() }
}

/// Non-unix targets have no uid; only the regular-file check applies there.
#[cfg(not(unix))]
pub(crate) fn effective_uid() -> u32 {
    0
}

/// Refuses a secret file that is not a regular file, is accessible by group
/// or others, or is owned by another uid.
pub(crate) fn check_private_file(
    label: &str,
    path: &Path,
    metadata: &std::fs::Metadata,
    uid: u32,
) -> Result<(), String> {
    if !metadata.is_file() {
        return Err(format!(
            "{label} path is not a regular file: {}",
            path.display()
        ));
    }
    #[cfg(unix)]
    check_unix_owner_and_mode(label, path, metadata, uid)?;
    #[cfg(not(unix))]
    let _ = uid;
    Ok(())
}

#[cfg(unix)]
fn check_unix_owner_and_mode(
    label: &str,
    path: &Path,
    metadata: &std::fs::Metadata,
    uid: u32,
) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let mode = metadata.mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(format!(
            "{label} file {} has mode {mode:03o}; group and others must have no access (chmod 600)",
            path.display()
        ));
    }
    if metadata.uid() != uid {
        return Err(format!(
            "{label} file {} is owned by uid {}, but the node runs as uid {uid}",
            path.display(),
            metadata.uid()
        ));
    }
    Ok(())
}

/// Reads a secret file after [`check_private_file`] against the process uid.
pub(crate) fn read_private_file(label: &str, path: &Path) -> Result<String, String> {
    read_private_file_as(label, path, effective_uid())
}

fn read_private_file_as(label: &str, path: &Path, uid: u32) -> Result<String, String> {
    let mut file = std::fs::File::open(path)
        .map_err(|error| format!("cannot open {label} file {}: {error}", path.display()))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot inspect {label} file {}: {error}", path.display()))?;
    check_private_file(label, path, &metadata, uid)?;
    let mut contents = String::new();
    file.read_to_string(&mut contents)
        .map_err(|error| format!("cannot read {label} file {}: {error}", path.display()))?;
    Ok(contents)
}

/// Resolves a secret given in an environment variable. `@<path>` reads the
/// private file at `path`; anything else is the secret itself.
///
/// Returns the secret and whether it came from a file. File contents keep
/// everything but a single trailing line break, so the caller decides how
/// much whitespace is significant.
pub(crate) fn resolve_secret(variable: &str, configured: &str) -> Result<(String, bool), String> {
    let Some(path) = configured.strip_prefix('@') else {
        return Ok((configured.to_owned(), false));
    };
    if path.is_empty() {
        return Err(format!("{variable} @file reference must contain a path"));
    }
    let mut value = read_private_file(variable, Path::new(path))?;
    if value.ends_with('\n') {
        value.pop();
        if value.ends_with('\r') {
            value.pop();
        }
    }
    if value.is_empty() {
        return Err(format!("{variable} file is empty: {path}"));
    }
    Ok((value, true))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn write_with_mode(dir: &Path, name: &str, contents: &str, mode: u32) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, contents).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn a_private_file_of_the_process_user_is_read() {
        let dir = tempfile::tempdir().unwrap();
        for mode in [0o600, 0o400] {
            let path = write_with_mode(dir.path(), &format!("key-{mode:o}"), "ab\n", mode);
            assert_eq!(read_private_file("TEST_KEY", &path).unwrap(), "ab\n");
        }
    }

    #[test]
    fn a_file_readable_by_group_or_others_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        for mode in [0o644, 0o640, 0o604, 0o660, 0o602] {
            let path = write_with_mode(dir.path(), &format!("key-{mode:o}"), "ab", mode);
            let error = read_private_file("TEST_KEY", &path).unwrap_err();
            assert!(error.contains("chmod 600"), "{mode:o}: {error}");
            assert!(
                !error.contains("ab"),
                "the error must not echo the secret: {error}"
            );
        }
    }

    #[test]
    fn a_file_owned_by_another_uid_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_with_mode(dir.path(), "key", "ab", 0o600);
        let other = effective_uid().wrapping_add(1);
        let error = read_private_file_as("TEST_KEY", &path, other).unwrap_err();
        assert!(error.contains("is owned by uid"), "{error}");
    }

    #[test]
    fn a_directory_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let error = read_private_file("TEST_KEY", dir.path()).unwrap_err();
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[test]
    fn a_symlink_is_checked_at_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let open = write_with_mode(dir.path(), "open", "ab", 0o644);
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&open, &link).unwrap();
        assert!(read_private_file("TEST_KEY", &link).is_err());
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_private_file("TEST_KEY", &link).unwrap(), "ab");
    }

    #[test]
    fn resolve_secret_reads_a_file_reference_and_keeps_inline_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_with_mode(dir.path(), "pw", " pass word \r\n", 0o600);
        let configured = format!("@{}", path.display());
        assert_eq!(
            resolve_secret("TEST_PW", &configured).unwrap(),
            (" pass word ".to_owned(), true)
        );
        assert_eq!(
            resolve_secret("TEST_PW", "inline").unwrap(),
            ("inline".to_owned(), false)
        );
        assert!(resolve_secret("TEST_PW", "@").is_err());

        let empty = write_with_mode(dir.path(), "empty", "\n", 0o600);
        let error = resolve_secret("TEST_PW", &format!("@{}", empty.display())).unwrap_err();
        assert!(error.contains("is empty"), "{error}");

        let open = write_with_mode(dir.path(), "open", "secret", 0o644);
        assert!(resolve_secret("TEST_PW", &format!("@{}", open.display())).is_err());
    }
}
