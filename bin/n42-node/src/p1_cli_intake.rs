//! Profile 1: reth CLI commands that bring blocks or state into a datadir
//! without the Profile-1 header gate are refused on a Profile-1 chain.
//!
//! `cli.run` runs every reth subcommand other than `node` with reth's
//! Ethereum components (`EthBeaconConsensus`, the Ethereum EVM), not
//! `N42Consensus`, so the gate reth's consensus hook runs on the node
//! (`N42Consensus::validate_header_against_parent`) never sees what they
//! import. Their file and devp2p readers also seal headers under the
//! Ethereum header hash, which is never a Profile-1 block hash, so none of
//! them can import a Profile-1 chain correctly anyway. Refusing them is
//! simpler and sounder than rewiring them to N42's components.

use reth_cli::chainspec::ChainSpecParser;
use reth_cli_commands::stage::Subcommands as StageSubcommands;
use reth_ethereum_cli::Commands;

/// The name of `command` when it brings external blocks or state into the
/// datadir outside the node's gated intake, else `None`:
/// - `import` (RLP block files) and `import-era` (ERA1 archives),
/// - `stage run` (a stage over devp2p downloads or re-execution) and
///   `stage dump` (the same into a new datadir),
/// - `init-state` (a state dump and, with `--without-evm`, a header file),
/// - `download` (a whole datadir snapshot).
///
/// `stage drop` and `stage unwind` only remove data and stay available for
/// recovery; read-only commands (`db`, `export-era`, `re-execute`, ...) and
/// `node` (gated) are not affected.
pub(crate) fn ungated_intake_command<C, Ext, SubCmd>(
    command: &Commands<C, Ext, SubCmd>,
) -> Option<&'static str>
where
    C: ChainSpecParser,
    Ext: clap::Args + std::fmt::Debug,
    SubCmd: clap::Subcommand + std::fmt::Debug,
{
    match command {
        Commands::Import(_) => Some("import"),
        Commands::ImportEra(_) => Some("import-era"),
        Commands::InitState(_) => Some("init-state"),
        Commands::Download(_) => Some("download"),
        Commands::Stage(stage) => match stage.command {
            StageSubcommands::Run(_) => Some("stage run"),
            StageSubcommands::Dump(_) => Some("stage dump"),
            StageSubcommands::Drop(_) | StageSubcommands::Unwind(_) => None,
        },
        _ => None,
    }
}

/// Refuses an [`ungated_intake_command`] on a chain whose genesis declares
/// Profile 1. Other chains are unchanged.
pub(crate) fn refuse_profile1_ungated_intake<C, Ext, SubCmd>(
    command: &Commands<C, Ext, SubCmd>,
    genesis: &alloy_genesis::Genesis,
) -> eyre::Result<()>
where
    C: ChainSpecParser,
    Ext: clap::Args + std::fmt::Debug,
    SubCmd: clap::Subcommand + std::fmt::Debug,
{
    if !n42_chainspec::profile1::genesis_declares_profile(genesis) {
        return Ok(());
    }
    if let Some(name) = ungated_intake_command(command) {
        eyre::bail!(
            "refusing `{name}` on a Profile-1 chain: it brings blocks or state in with reth's \
             Ethereum components, outside the Profile-1 header gate (B1-B4, B8-B10, B13, B14, \
             A23) and the Profile-1 block hash; a Profile-1 node imports blocks only through \
             `node` (consensus, catch-up, the Engine API) or a CP1 snapshot"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chainspec_parser::N42ChainSpecParser;
    use clap::Parser;
    use reth_ethereum_cli::Cli;
    use std::path::Path;

    fn v1_genesis() -> String {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/n42-chainspec/testdata/profile1/V1/genesis_8s.json")
            .display()
            .to_string()
    }

    fn parse(args: &[&str]) -> Cli<N42ChainSpecParser> {
        Cli::<N42ChainSpecParser>::try_parse_from(
            std::iter::once("n42-node").chain(args.iter().copied()),
        )
        .unwrap_or_else(|error| panic!("{args:?}: {error}"))
    }

    /// The verdict of `args` given with `--chain chain`.
    fn verdict(args: &[&str], chain: &str) -> eyre::Result<()> {
        let mut argv = args.to_vec();
        argv.extend(["--chain", chain]);
        let cli = parse(&argv);
        let spec = cli
            .command
            .chain_spec()
            .expect("the command takes --chain")
            .clone();
        refuse_profile1_ungated_intake(&cli.command, &spec.genesis)
    }

    const REFUSED: [&[&str]; 6] = [
        &["import", "blocks.rlp"],
        &["import-era", "--path", "era"],
        &["init-state", "state.jsonl"],
        &["download"],
        &["stage", "run", "headers", "--from", "0", "--to", "1"],
        &[
            "stage",
            "dump",
            "execution",
            "--output-datadir",
            "out",
            "--from",
            "0",
            "--to",
            "1",
        ],
    ];
    const ALLOWED: [&[&str]; 4] = [
        &["stage", "drop", "headers"],
        &["stage", "unwind", "num-blocks", "1"],
        &["db", "stats"],
        &["init"],
    ];

    /// On a Profile-1 chain the ungated intake commands are refused, with
    /// the command named; removal, read-only and init commands are not.
    #[test]
    fn profile1_chain_refuses_ungated_intake_commands() {
        let chain = v1_genesis();
        for args in REFUSED {
            let error = verdict(args, &chain).expect_err(&format!("{args:?}"));
            let name =
                ungated_intake_command(&parse(&[args, &["--chain", &chain]].concat()).command)
                    .expect("named");
            assert!(
                error
                    .to_string()
                    .contains(&format!("refusing `{name}` on a Profile-1 chain")),
                "{error}"
            );
        }
        for args in ALLOWED {
            verdict(args, &chain).unwrap_or_else(|error| panic!("{args:?}: {error}"));
        }
    }

    /// Any other chain runs every command as before.
    #[test]
    fn other_chains_run_every_command() {
        for args in REFUSED.into_iter().chain(ALLOWED) {
            verdict(args, "dev").unwrap_or_else(|error| panic!("{args:?}: {error}"));
        }
    }
}
