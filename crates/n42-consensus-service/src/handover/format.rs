//! The form of the handover file, version 1.
//!
//! A directory holds `handover.json` and one file per block, `<block hash>-<length>.block`:
//! the answer to a `block_by_hash/1` request for that block. The JSON names no path.
//!
//! Every member is required, `null` where the writer records no such thing. A member that is
//! missing, doubled, unknown or spelled in another way than here is refused. `checksum` is
//! the SHA-256 of all other members in canonical form: names sorted, no white space.

use super::{HandoverError, sha256};
use alloy_primitives::{B256, Bytes};
use n42_network::gov5_rpc::{MAX_BLOCK_REPLY_BYTES, encode_block_reply};
use n42_network::h2_wire::{decode_h2_qc, encode_h2_qc};
use n42_network::{h2_bridge::quorum_certificate_to_h2, quorum_certificate_from_h2};
use n42_primitives::consensus::QuorumCertificate;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub const FILE_NAME: &str = "handover.json";
pub const FORMAT: &str = "n42-handover";
pub const VERSION: u32 = 1;
pub const MAX_JSON_BYTES: u64 = 256 * 1024;
pub const MAX_BLOCKS: usize = 64;
/// Of all block files together.
pub const MAX_TOTAL_BLOCK_BYTES: u64 = 1 << 30;
pub const MAX_RECORDS: usize = 32;
const MAX_TEXT: usize = 64;
const MAX_QC_BYTES: usize = 2048;
/// The member that a halted member's file has and that this version does not take.
const HALTED: &str = "halted_execution";

/// What a certificate's signers signed.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Domain {
    Prepare,
    Commit,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HandoverFile {
    pub format: String,
    pub version: u32,
    pub chain_id: u64,
    pub genesis_hash: B256,
    /// Of the lock's view.
    pub epoch: u64,
    pub validator_set_hash: B256,
    pub member_index: u32,
    pub public_key: Bytes,
    /// The highest view the key signed anything in. A reader goes by this member alone.
    pub signed_up_to: u64,
    /// Where it comes from, for a person to read.
    pub signed_parts: SignedParts,
    /// The fixed record files of the directory, for the writer's second look.
    pub records: Vec<RecordHash>,
    pub lock: LockEntry,
    /// The highest commit whose place is known.
    #[serde(deserialize_with = "present")]
    pub commit: Option<CommitEntry>,
    pub lock_block: LockBlock,
    pub chain: ChainPart,
    /// Above `commit` up to the lock's block, the lowest first.
    pub blocks: Vec<BlockEntry>,
    /// Unix seconds.
    pub created_at: u64,
    pub client: String,
    pub tool_version: String,
    pub checksum: B256,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SignedParts {
    #[serde(deserialize_with = "present")]
    pub vote: Option<u64>,
    #[serde(deserialize_with = "present")]
    pub commit_vote: Option<u64>,
    #[serde(deserialize_with = "present")]
    pub timeout: Option<u64>,
    #[serde(deserialize_with = "present")]
    pub proposal: Option<u64>,
    #[serde(deserialize_with = "present")]
    pub floor: Option<u64>,
    #[serde(deserialize_with = "present")]
    pub entered: Option<u64>,
}

/// A record file; both values are `null` when it is not there.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecordHash {
    pub name: String,
    #[serde(deserialize_with = "present")]
    pub len: Option<u64>,
    #[serde(deserialize_with = "present")]
    pub sha256: Option<B256>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LockEntry {
    pub domain: Domain,
    pub view: u64,
    /// In the H2 SSZ form.
    pub qc: Bytes,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CommitEntry {
    pub hash: B256,
    #[serde(deserialize_with = "present")]
    pub height: Option<u64>,
    pub view: u64,
    /// In the H2 SSZ form.
    pub qc: Bytes,
}

/// Where the lock's block is.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LockBlock {
    /// The last one of `blocks`.
    InFile,
    /// It is the block of `commit`.
    Committed,
    Missing,
}

/// Whether `blocks` begin at the child of `commit`, or of genesis without one.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChainPart {
    Whole,
    Part,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BlockEntry {
    pub number: u64,
    pub hash: B256,
    /// Of its file.
    pub len: u64,
    /// Of its file.
    pub sha256: B256,
}

impl BlockEntry {
    /// The entry of a block, and the bytes of its file.
    pub fn of(
        number: u64,
        hash: B256,
        rlp: &[u8],
        genesis_hash: B256,
    ) -> Result<(Self, Vec<u8>), HandoverError> {
        let raw = encode_block_reply(rlp, genesis_hash).map_err(|error| HandoverError::Block {
            hash,
            reason: error.to_string(),
        })?;
        let entry = Self {
            number,
            hash,
            len: raw.len() as u64,
            sha256: sha256(&raw),
        };
        Ok((entry, raw))
    }

    pub fn file_name(&self) -> String {
        format!("{:x}-{}.block", self.hash, self.len)
    }
}

/// An `Option` whose member has to be there, `null` or not.
fn present<'de, D, T>(from: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(from)
}

/// A file of the right form. What it says is checked by [`Handover::verify`].
#[derive(Clone, Debug)]
pub struct Handover {
    dir: PathBuf,
    /// Of the whole JSON file.
    pub sha256: B256,
    pub file: HandoverFile,
}

impl Handover {
    /// A file whose blocks lie in `dir`.
    pub(super) fn from_parts(dir: &Path, file: HandoverFile, sha256: B256) -> Self {
        Self {
            dir: dir.to_owned(),
            sha256,
            file,
        }
    }

    /// Reads `handover.json` in `dir`. No block file is opened.
    pub fn read(dir: &Path) -> Result<Self, HandoverError> {
        let raw = read_regular(&dir.join(FILE_NAME), MAX_JSON_BYTES)?;
        Ok(Self {
            dir: dir.to_owned(),
            sha256: sha256(&raw),
            file: decode(&raw)?,
        })
    }

    /// The bytes of a block file, held against its length and its checksum.
    pub(super) fn block_file(&self, entry: &BlockEntry) -> Result<Vec<u8>, HandoverError> {
        let raw = read_regular(&self.dir.join(entry.file_name()), entry.len)?;
        if raw.len() as u64 != entry.len || sha256(&raw) != entry.sha256 {
            return Err(HandoverError::Block {
                hash: entry.hash,
                reason: "its file does not have the length and the checksum named".to_owned(),
            });
        }
        Ok(raw)
    }
}

/// Reads a regular file of at most `limit` bytes; a link is refused.
fn read_regular(path: &Path, limit: u64) -> Result<Vec<u8>, HandoverError> {
    let io = |source| HandoverError::Io {
        path: path.to_owned(),
        source,
    };
    let refuse = |what: &str| HandoverError::Format(format!("{}: {what}", path.display()));
    let file = std::fs::OpenOptions::new()
        .read(true)
        // Non-blocking: a pipe in its place holds nobody up.
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(io)?;
    if !file.metadata().map_err(io)?.is_file() {
        return Err(refuse("not a regular file"));
    }
    let mut raw = Vec::new();
    (file.take(limit.saturating_add(1)))
        .read_to_end(&mut raw)
        .map_err(io)?;
    if raw.len() as u64 > limit {
        return Err(refuse(&format!("more than {limit} bytes")));
    }
    Ok(raw)
}

/// The bytes of the JSON file; sets the checksum. What this gives, [`decode`] takes.
pub fn encode(file: &mut HandoverFile) -> Result<Vec<u8>, HandoverError> {
    let shape = |error: serde_json::Error| HandoverError::Format(error.to_string());
    file.checksum = checksum(&serde_json::to_value(&*file).map_err(shape)?);
    let mut raw = serde_json::to_vec_pretty(file).map_err(shape)?;
    raw.push(b'\n');
    decode(&raw)?;
    Ok(raw)
}

/// Reads the bytes of the JSON file: its form, its checksum and the limits.
pub fn decode(raw: &[u8]) -> Result<HandoverFile, HandoverError> {
    let shape = |error: serde_json::Error| HandoverError::Format(error.to_string());
    if raw.len() as u64 > MAX_JSON_BYTES {
        return Err(HandoverError::Format("the JSON is too large".to_owned()));
    }
    let value: Value = serde_json::from_slice(raw).map_err(shape)?;
    if value["format"].as_str() != Some(FORMAT) {
        return Err(HandoverError::Format(format!("`format` is not {FORMAT}")));
    }
    if value["version"].as_u64() != Some(u64::from(VERSION)) {
        return Err(HandoverError::Format(format!(
            "version {}; this node knows version {VERSION}",
            value["version"]
        )));
    }
    if let Some(halt) = value.get(HALTED) {
        return Err(HandoverError::Halted(halt.to_string()));
    }
    // From the bytes: `value` keeps one of two members of the same name.
    let file: HandoverFile = serde_json::from_slice(raw).map_err(shape)?;
    let written = serde_json::to_value(&file).map_err(shape)?;
    if canonical(&value) != canonical(&written) {
        return Err(HandoverError::Format(
            "a value is not spelled as this format has it".to_owned(),
        ));
    }
    if checksum(&value) != file.checksum {
        return Err(HandoverError::Format(
            "the checksum does not match".to_owned(),
        ));
    }
    check_shape(&file).map_err(HandoverError::Format)?;
    Ok(file)
}

fn check_shape(file: &HandoverFile) -> Result<(), String> {
    if file.public_key.len() != 48 {
        return Err(format!("a public key of {} bytes", file.public_key.len()));
    }
    let commit = file.commit.as_ref().map(|commit| &commit.qc);
    for qc in [Some(&file.lock.qc), commit].into_iter().flatten() {
        if qc.is_empty() || qc.len() > MAX_QC_BYTES {
            return Err(format!("a certificate of {} bytes", qc.len()));
        }
    }
    if file.signed_up_to == 0 {
        return Err("signed_up_to is 0; a file is for a key with a signature on record".to_owned());
    }
    if file.records.is_empty() || file.records.len() > MAX_RECORDS {
        return Err(format!("{} records", file.records.len()));
    }
    for record in &file.records {
        if record.len.is_some() != record.sha256.is_some() {
            return Err(format!("record {} is half named", record.name));
        }
    }
    let names = file.records.iter().map(|record| &record.name);
    for text in names.chain([&file.client, &file.tool_version]) {
        let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"._+-".contains(&byte);
        if text.is_empty() || text.len() > MAX_TEXT || !text.bytes().all(plain) {
            return Err(format!("the text {text:?}"));
        }
    }
    let fits = match file.lock_block {
        LockBlock::InFile => !file.blocks.is_empty(),
        LockBlock::Committed => {
            file.blocks.is_empty() && file.chain == ChainPart::Whole && file.commit.is_some()
        }
        LockBlock::Missing => file.blocks.is_empty() && file.chain == ChainPart::Part,
    };
    if !fits {
        return Err(format!(
            "lock_block {:?} and chain {:?} do not go with {} blocks",
            file.lock_block,
            file.chain,
            file.blocks.len()
        ));
    }
    if file.blocks.len() > MAX_BLOCKS {
        return Err(format!(
            "{} blocks, at most {MAX_BLOCKS}",
            file.blocks.len()
        ));
    }
    let mut total = 0u64;
    for block in &file.blocks {
        if block.len == 0 || block.len > MAX_BLOCK_REPLY_BYTES as u64 {
            return Err(format!("block {} of {} bytes", block.hash, block.len));
        }
        total = total.saturating_add(block.len);
    }
    if total > MAX_TOTAL_BLOCK_BYTES {
        return Err(format!("{total} bytes of blocks"));
    }
    Ok(())
}

pub(super) fn checksum(value: &Value) -> B256 {
    let mut value = value.clone();
    if let Some(members) = value.as_object_mut() {
        members.remove("checksum");
    }
    sha256(canonical(&value).as_bytes())
}

/// Names sorted, no white space. Sorted here: the order of a [`Value`] depends on how
/// `serde_json` was built.
fn canonical(value: &Value) -> String {
    fn write(value: &Value, out: &mut String) {
        match value {
            Value::Object(members) => {
                let mut members: Vec<_> = members.iter().collect();
                members.sort_by_key(|(name, _)| name.as_str());
                out.push('{');
                for (at, (name, value)) in members.into_iter().enumerate() {
                    if at > 0 {
                        out.push(',');
                    }
                    out.push_str(&Value::from(name.as_str()).to_string());
                    out.push(':');
                    write(value, out);
                }
                out.push('}');
            }
            Value::Array(values) => {
                out.push('[');
                for (at, value) in values.iter().enumerate() {
                    if at > 0 {
                        out.push(',');
                    }
                    write(value, out);
                }
                out.push(']');
            }
            other => out.push_str(&other.to_string()),
        }
    }
    let mut out = String::new();
    write(value, &mut out);
    out
}

/// A certificate in the H2 SSZ form.
pub fn encode_qc(qc: &QuorumCertificate) -> Result<Bytes, String> {
    let wire = quorum_certificate_to_h2(qc).map_err(|error| error.to_string())?;
    encode_h2_qc(&wire)
        .map(Bytes::from)
        .map_err(|error| error.to_string())
}

/// Reads a certificate for a set of `members`; only the one form of it is taken.
pub(super) fn decode_qc(raw: &[u8], members: u32) -> Result<QuorumCertificate, String> {
    let wire = decode_h2_qc(raw).map_err(|error| error.to_string())?;
    let qc = quorum_certificate_from_h2(wire).map_err(|error| error.to_string())?;
    if qc.signers.len() != members as usize {
        return Err(format!("its bitmap is for {} members", qc.signers.len()));
    }
    if encode_qc(&qc)?.as_ref() != raw {
        return Err("it is not in the canonical form".to_owned());
    }
    Ok(qc)
}
