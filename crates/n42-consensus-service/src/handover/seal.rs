//! What a retired directory says of its file: which one it gave, and which new directory
//! took it.
//!
//! The note of use names the file and a random token of the new directory. It is written
//! once and never changed, so the file is for the directory with that token alone. Name and
//! form are those of n42-rs, and a directory that n42-rs retired is read as well.

use super::export::{hash_file, read_mark};
use super::{HandoverError, HandoverFile, sha256};
use crate::persistence::RETIRED_FILE;
use alloy_primitives::B256;
use n42_jmt::snapshot::sync_parent_directory;
use std::io::{self, Write as _};
use std::path::Path;

/// The note of use.
pub const USED_FILE: &str = "handover-used";
const USED_TAG: &[u8; 8] = b"N42HUSE1";
/// The mark of a directory that n42-rs retired: two lines, then the file.
const RS_MARK: &str = "handed-over";
const RS_LINE: &str = "a handover file was written from this directory; do not start it again\n";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Used {
    /// SHA-256 of `handover.json`.
    pub file: B256,
    pub token: B256,
}

fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0u32, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg())
        })
    })
}

fn at(path: &Path) -> impl FnOnce(io::Error) -> HandoverError + '_ {
    move |source| HandoverError::Io {
        path: path.to_owned(),
        source,
    }
}

fn read(path: &Path) -> Result<Option<Vec<u8>>, HandoverError> {
    match std::fs::read(path) {
        Ok(raw) => Ok(Some(raw)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(at(path)(error)),
    }
}

pub fn read_used(dir: &Path) -> Result<Option<Used>, HandoverError> {
    let path = dir.join(USED_FILE);
    let Some(raw) = read(&path)? else {
        return Ok(None);
    };
    let whole =
        raw.len() == 76 && raw[..8] == *USED_TAG && raw[72..] == crc32(&raw[..72]).to_le_bytes();
    if !whole {
        let text = "it does not say which directory took the handover file";
        return Err(at(&path)(io::Error::new(io::ErrorKind::InvalidData, text)));
    }
    Ok(Some(Used {
        file: B256::from_slice(&raw[8..40]),
        token: B256::from_slice(&raw[40..72]),
    }))
}

/// Writes the note, durably. Of two starts at once one makes it.
pub(super) fn write_used(dir: &Path, used: Used) -> Result<(), HandoverError> {
    let mut raw = USED_TAG.to_vec();
    raw.extend_from_slice(used.file.as_slice());
    raw.extend_from_slice(used.token.as_slice());
    let sum = crc32(&raw);
    raw.extend_from_slice(&sum.to_le_bytes());
    let path = dir.join(USED_FILE);
    let tmp = dir.join(format!("{USED_FILE}-{:x}.tmp", used.token));
    let write = || {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&raw)?;
        file.sync_all()?;
        // Fails if there is a note already.
        let linked = std::fs::hard_link(&tmp, &path);
        std::fs::remove_file(&tmp)?;
        linked?;
        sync_parent_directory(&path)
    };
    write().map_err(at(&path))
}

/// The SHA-256 of the file that the retired directory `dir` gave.
fn given(dir: &Path) -> Result<B256, HandoverError> {
    if let Some(mark) = read_mark(dir)? {
        return Ok(mark.sha256);
    }
    let path = dir.join(RS_MARK);
    let Some(raw) = read(&path)? else {
        return Err(HandoverError::Start(format!(
            "{} is not retired: neither {RETIRED_FILE} nor {RS_MARK} is there. It has to be the directory that gave the file",
            dir.display()
        )));
    };
    let json = raw.strip_prefix(RS_LINE.as_bytes()).and_then(|rest| {
        let end = rest.iter().position(|byte| *byte == b'\n')?;
        let hash = sha256(&rest[end + 1..]);
        (rest[..end] == *format!("sha256 {hash}").as_bytes()).then_some(hash)
    });
    json.ok_or_else(|| {
        let text = "it does not hold the handover file of this directory";
        at(&path)(io::Error::new(io::ErrorKind::InvalidData, text))
    })
}

/// Whether `dir` gave `file` and is as it was then.
pub(super) fn check_sealed(
    dir: &Path,
    file: &HandoverFile,
    made: B256,
) -> Result<(), HandoverError> {
    let named = given(dir)?;
    if named != made {
        return Err(HandoverError::Start(format!(
            "{} gave the file of SHA-256 {named}, and this one is {made}",
            dir.display()
        )));
    }
    for record in &file.records {
        if hash_file(dir, &record.name)? != *record {
            return Err(HandoverError::Start(format!(
                "{} is not as it was when it gave the file: {} has changed",
                dir.display(),
                record.name
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_checksum_is_that_of_zip() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn a_note_is_written_once() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_used(dir.path()).unwrap(), None);
        let used = |byte| Used {
            file: B256::repeat_byte(1),
            token: B256::repeat_byte(byte),
        };
        write_used(dir.path(), used(2)).unwrap();
        write_used(dir.path(), used(3)).unwrap_err();
        assert_eq!(read_used(dir.path()).unwrap(), Some(used(2)));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        let path = dir.path().join(USED_FILE);
        let mut raw = std::fs::read(&path).unwrap();
        raw[50] ^= 1;
        std::fs::write(&path, raw).unwrap();
        read_used(dir.path()).unwrap_err();
    }

    #[test]
    fn the_mark_of_the_other_client_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let hash = sha256(b"{}");
        let mark = |hash: B256| {
            std::fs::write(
                dir.path().join(RS_MARK),
                format!("{RS_LINE}sha256 {hash}\n{{}}"),
            )
        };
        mark(hash).unwrap();
        assert_eq!(given(dir.path()).unwrap(), hash);
        mark(B256::ZERO).unwrap();
        given(dir.path()).unwrap_err();
    }
}
