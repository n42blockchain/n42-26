//! `n42-node export-handover`: the handover file of a member that has ended.

use alloy_genesis::Genesis;
use clap::Parser;
use n42_consensus::protocol::quorum::ConsensusSigningProfile;
use n42_consensus::{LeaderSchedule, ValidatorSet};
use n42_consensus_service::handover::Member;
use n42_consensus_service::handover::export::{Request, check, export};
use n42_primitives::consensus::H2V4ChainIdentity;
use reth_cli::chainspec::ChainSpecParser;
use std::path::PathBuf;

pub const COMMAND: &str = "export-handover";

/// Write the handover file of a validator that has ended, for one new directory.
#[derive(Debug, Parser)]
#[command(name = "n42-node export-handover")]
struct Args {
    /// The genesis file of the chain.
    #[arg(long)]
    chain: String,
    /// The validator's index in the genesis.
    #[arg(long)]
    member: u32,
    /// Its consensus directory (N42_DATA_DIR).
    #[arg(long)]
    dir: PathBuf,
    /// The new directory for the file.
    #[arg(long)]
    out: PathBuf,
    /// The logs of the validator in that directory. Without a first_start.json there: every
    /// one since its first start. With it: every one that there is, for one halt is in the
    /// log alone, if the note could not be written (void views of a wrong start head).
    #[arg(long = "log", num_args = 1..)]
    logs: Vec<PathBuf>,
    /// Write the file and retire the directory: no node starts there again. Without it
    /// everything is checked and nothing is written.
    #[arg(long)]
    retire: bool,
}

/// The member `index` of the chain of `genesis`.
pub fn member_of(
    genesis: &Genesis,
    genesis_hash: alloy_primitives::B256,
    index: u32,
) -> eyre::Result<Member> {
    let Some((_, config)) = n42_chainspec::profile1::resolve_genesis_profile(genesis)? else {
        eyre::bail!("a handover file is for a Profile-1 chain only");
    };
    let schedule = LeaderSchedule::resolve_profile1(&config, None, None)?.schedule;
    let consensus = config.consensus_config();
    let chain_id = genesis.config.chain_id;
    let validators =
        ValidatorSet::try_new(&consensus.initial_validators, consensus.fault_tolerance)?;
    if !validators.contains(index) {
        eyre::bail!(
            "member {index}: the genesis has {} validators",
            validators.len()
        );
    }
    Ok(Member {
        chain_id,
        genesis_hash,
        signing: ConsensusSigningProfile::H2V4(H2V4ChainIdentity {
            chain_id,
            genesis_hash,
        }),
        validators,
        index,
        schedule,
        epoch_length: consensus.epoch_length,
        profile1: true,
    })
}

/// Runs the command; `args` begins with the name of the program and [`COMMAND`].
pub fn run(args: impl Iterator<Item = std::ffi::OsString>) -> eyre::Result<()> {
    let args = Args::parse_from(args.skip(1));
    let chain = crate::chainspec_parser::N42ChainSpecParser::parse(&args.chain)?;
    let member = member_of(&chain.genesis, chain.genesis_hash(), args.member)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let request = Request {
        dir: &args.dir,
        out: &args.out,
        member: &member,
        logs: &args.logs,
        now,
        tool_version: env!("CARGO_PKG_VERSION"),
    };
    let made = if args.retire {
        println!(
            "retiring {}: there is no way back; no node starts there again, and none may be started there that does not know the mark",
            args.dir.display()
        );
        export(&request)?
    } else {
        check(&request)?
    };
    let file = &made.file;
    println!("signed up to : view {}", file.signed_up_to);
    println!(
        "lock         : view {} ({:?})",
        file.lock.view, file.lock.domain
    );
    match &file.commit {
        Some(commit) => println!("commit       : view {}, {}", commit.view, commit.hash),
        None => println!("commit       : none"),
    }
    println!(
        "blocks       : {}, lock's block {:?}",
        file.blocks.len(),
        file.lock_block
    );
    println!("least floor  : {}", made.least_floor);
    if made.unseen > 0 {
        println!(
            "not checked  : {} processes of other users; see that none of them is a node in this directory",
            made.unseen
        );
    }
    if args.retire {
        println!(
            "written      : {}, sha256 {}",
            args.out.display(),
            made.sha256
        );
    } else {
        println!("nothing was written; --retire writes the file and retires the directory");
    }
    Ok(())
}
