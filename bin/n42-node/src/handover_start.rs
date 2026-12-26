//! `--consensus.handover`: a validator starts in a new directory with the handover file of
//! its old one.

use crate::handover_export::member_of;
use alloy_genesis::Genesis;
use alloy_primitives::B256;
use n42_consensus::ValidatorSet;
use n42_consensus_service::handover::Member;
use n42_consensus_service::handover::start::{self, Plan, Request, Taking};
use n42_primitives::bls::BlsPublicKey;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tracing::{info, warn};

/// The directory of the handover file.
pub const FILE_FLAG: &str = "--consensus.handover";
/// The retired consensus directory that gave it.
pub const SEALED_FLAG: &str = "--consensus.handover-sealed";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Given {
    pub file: PathBuf,
    pub sealed: PathBuf,
}

static GIVEN: OnceLock<Given> = OnceLock::new();

pub fn set_given(given: Given) {
    let _ = GIVEN.set(given);
}

pub fn given() -> Option<&'static Given> {
    GIVEN.get()
}

/// Takes both flags out of the command, with `=` or as two words.
pub fn take_flags(
    args: impl IntoIterator<Item = OsString>,
) -> Result<(Vec<OsString>, Option<Given>), String> {
    let (mut rest, mut file, mut sealed) = (Vec::new(), None, None);
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let text = arg.to_string_lossy().into_owned();
        let (name, value) = match text.split_once('=') {
            Some((name, value)) => (name.to_owned(), Some(OsString::from(value))),
            None => (text, None),
        };
        let slot = match name.as_str() {
            FILE_FLAG => &mut file,
            SEALED_FLAG => &mut sealed,
            _ => {
                rest.push(arg);
                continue;
            }
        };
        let value = value
            .or_else(|| args.next())
            .filter(|value| !value.is_empty() && !value.to_string_lossy().starts_with("--"));
        let value = value.ok_or_else(|| format!("{name} needs a directory"))?;
        if slot.replace(PathBuf::from(value)).is_some() {
            return Err(format!("{name} is there twice"));
        }
    }
    match (file, sealed) {
        (None, None) => Ok((rest, None)),
        (Some(file), Some(sealed)) => Ok((rest, Some(Given { file, sealed }))),
        _ => Err(format!("{FILE_FLAG} and {SEALED_FLAG} go together")),
    }
}

/// What a start of this member needs to know.
pub struct Start<'a> {
    pub vote_log_path: &'a Path,
    pub genesis: &'a Genesis,
    pub genesis_hash: B256,
    pub validators: &'a ValidatorSet,
    pub key: &'a BlsPublicKey,
    pub floor: Option<u64>,
    /// A validator that can wait: Profile 1, others in its set.
    pub may_wait: bool,
    /// Another flag that says how the key starts.
    pub other_flag: bool,
}

/// Checks the handover file of the command and takes it, before anything else is written.
/// `check_floor` is asked in between. `None` without a file, or where it is left out.
pub fn begin(
    start: &Start<'_>,
    check_floor: impl FnOnce(u64) -> eyre::Result<()>,
) -> eyre::Result<Option<(Box<Taking>, Member)>> {
    start::check_lock(start.vote_log_path)?;
    let Some(given) = given() else {
        start::refuse_half_begun(start.vote_log_path)?;
        return Ok(None);
    };
    if !start.may_wait {
        eyre::bail!("{FILE_FLAG} is for a Profile-1 validator with others in its set");
    }
    if start.other_flag {
        eyre::bail!("{FILE_FLAG} does not go with a flag for the first start of a chain");
    }
    let Some(floor) = start.floor.filter(|floor| *floor > 0) else {
        eyre::bail!("{FILE_FLAG} needs a vote floor above 0 beside it");
    };
    let Some(index) = start.validators.index_of_public_key(start.key) else {
        eyre::bail!("{FILE_FLAG}: the key of this node is not in the validator set");
    };
    let member = member_of(start.genesis, start.genesis_hash, index)?;
    let plan = start::check(&Request {
        file: &given.file,
        sealed: &given.sealed,
        dir: start.vote_log_path.parent().unwrap_or(Path::new(".")),
        member: &member,
        floor,
    })?;
    match plan {
        Plan::LeftOut(why) => {
            warn!(target: "n42::cli", "{why}");
            Ok(None)
        }
        Plan::Take(taking) => {
            check_floor(floor)?;
            taking.begin()?;
            let least = taking.verified.least_floor(&member);
            if floor > least {
                warn!(target: "n42::cli", floor, least, "the vote floor is higher than the handover file needs: give exactly {least}, the least floor the export printed");
            }
            let lock = &taking.verified.lock;
            info!(target: "n42::cli", floor, signed_up_to = taking.verified.signed_up_to, lock_view = lock.view, lock_block = %lock.block_hash, blocks = taking.verified.blocks.len(), "the handover file is taken: this member signs nothing before the block of the lock is checked here, and votes above the floor");
            Ok(Some((taking, member)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_flags_are_taken_out() {
        let words = |text: &str| text.split(' ').map(OsString::from).collect::<Vec<_>>();
        let taken = take_flags(words(
            "n42-node node --consensus.handover /a --consensus.handover-sealed=/b --x",
        ));
        let given = Given {
            file: "/a".into(),
            sealed: "/b".into(),
        };
        assert_eq!(taken.unwrap(), (words("n42-node node --x"), Some(given)));
        assert_eq!(take_flags(words("n42-node node")).unwrap().1, None);
        for bad in [
            "--consensus.handover /a",
            "--consensus.handover-sealed /b",
            "--consensus.handover --consensus.handover-sealed /b",
            "--consensus.handover /a --consensus.handover /c --consensus.handover-sealed /b",
        ] {
            take_flags(words(bad)).unwrap_err();
        }
    }
}
