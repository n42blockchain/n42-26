//! Profile 1: the JSON-RPC `pending` block is empty.
//!
//! reth answers `pending` from a block it builds locally out of the pool
//! (`--rpc.pending-block full`, reth's default; `build_block` in reth's
//! `rpc-eth-api/src/helpers/pending_block.rs`). That builder knows nothing
//! of the Profile-1 includability rules, so it executes transactions no
//! Profile-1 leader can include (a self-sponsored EIP-7702 authorization,
//! for one). The `pending` block (`eth_getBlockByNumber`, ...) and the
//! account reads on its state (`eth_getBalance`, `eth_getCode`,
//! `eth_getStorageAt`, `eth_getProof`, ...) then show a balance and state
//! the chain will never reach. (reth 2.11 runs `eth_call`,
//! `eth_estimateGas` and the like at such a block on the latest state with
//! the next block's environment, `evm_env_at`.)
//!
//! On a Profile-1 chain `node` therefore runs with
//! `--rpc.pending-block empty`: reth still builds a `pending` block on its
//! latest block, but with no pool transactions (and, as for any locally
//! built pending block, no withdrawals, so no rewards), so a `pending`
//! state read answers the latest state. `none` (no pending block at all;
//! `pending` state reads fall back to the latest state as well) stays
//! available. An operator's explicit `full` is refused. Other chains are
//! unchanged.
//!
//! `eth_getTransactionCount(.., "pending")` is n42-node's own
//! (`n42_node::p1_admission::pending_nonce_module`, PR #135: the latest
//! nonce plus the sender's own pooled transactions) and is not affected.

use crate::chainspec_parser::N42ChainSpecParser;
use clap::{CommandFactory, parser::ValueSource};
use reth_cli::chainspec::ChainSpecParser;
use reth_ethereum_cli::{Cli, Commands};
use reth_rpc_eth_types::builder::config::PendingBlockKind;
use std::ffi::OsString;

/// The clap id of reth's `--rpc.pending-block` (`RpcServerArgs`).
const PENDING_BLOCK_ARG: &str = "rpc_pending_block";

/// Whether the operator gave `--rpc.pending-block` to `node` in `args`
/// (the full argument vector, program name first), as opposed to clap
/// filling in reth's default. Arguments that do not parse answer `false`;
/// the real parse reports them.
pub(crate) fn pending_block_set_by_operator(args: &[OsString]) -> bool {
    let Ok(matches) = Cli::<N42ChainSpecParser>::command().try_get_matches_from(args) else {
        return false;
    };
    matches
        .subcommand_matches("node")
        .and_then(|node| node.value_source(PENDING_BLOCK_ARG))
        .is_some_and(|source| source != ValueSource::DefaultValue)
}

/// On a chain whose genesis declares Profile 1, makes `node`'s pending
/// block `empty` unless the operator chose `empty` or `none`; an explicit
/// `full` is refused. Other chains and commands are unchanged.
pub(crate) fn profile1_pending_block<C, Ext, SubCmd>(
    command: &mut Commands<C, Ext, SubCmd>,
    genesis: &alloy_genesis::Genesis,
    set_by_operator: bool,
) -> eyre::Result<()>
where
    C: ChainSpecParser,
    Ext: clap::Args + std::fmt::Debug,
    SubCmd: clap::Subcommand + std::fmt::Debug,
{
    if !n42_chainspec::profile1::genesis_declares_profile(genesis) {
        return Ok(());
    }
    let Commands::Node(node) = command else {
        return Ok(());
    };
    match node.rpc.rpc_pending_block {
        PendingBlockKind::Full if set_by_operator => eyre::bail!(
            "refusing `--rpc.pending-block full` on a Profile-1 chain: reth builds that pending \
             block from the pool without the Profile-1 includability rules, so `pending` state \
             reads (eth_getBalance, eth_call, ...) would show transactions that can never be \
             included; use `empty` (the Profile-1 default) or `none`"
        ),
        PendingBlockKind::Full => node.rpc.rpc_pending_block = PendingBlockKind::Empty,
        PendingBlockKind::Empty | PendingBlockKind::None => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::path::Path;

    fn profile1_genesis() -> String {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/n42-chainspec/testdata/profile1/V1/genesis_8s.json")
            .display()
            .to_string()
    }

    /// `node --chain chain` plus `extra`: the verdict and, when accepted,
    /// the pending-block kind the node runs with.
    fn run(chain: &str, extra: &[&str]) -> eyre::Result<PendingBlockKind> {
        let args: Vec<OsString> = ["n42-node", "node", "--chain", chain]
            .iter()
            .chain(extra)
            .map(OsString::from)
            .collect();
        let set_by_operator = pending_block_set_by_operator(&args);
        let mut cli = Cli::<N42ChainSpecParser>::try_parse_from(&args)
            .unwrap_or_else(|error| panic!("{extra:?}: {error}"));
        let genesis = cli
            .command
            .chain_spec()
            .expect("node takes --chain")
            .genesis
            .clone();
        profile1_pending_block(&mut cli.command, &genesis, set_by_operator)?;
        let Commands::Node(node) = &cli.command else {
            unreachable!()
        };
        Ok(node.rpc.rpc_pending_block)
    }

    /// The operator's flag is told apart from reth's default, in both
    /// spellings, and only on `node`.
    #[test]
    fn the_operators_flag_is_told_from_the_default() {
        let args = |extra: &[&str]| -> Vec<OsString> {
            ["n42-node", "node", "--chain", "dev"]
                .iter()
                .chain(extra)
                .map(OsString::from)
                .collect()
        };
        assert!(!pending_block_set_by_operator(&args(&[])));
        assert!(!pending_block_set_by_operator(&args(&["--http"])));
        assert!(pending_block_set_by_operator(&args(&[
            "--rpc.pending-block",
            "full"
        ])));
        assert!(pending_block_set_by_operator(&args(&[
            "--rpc.pending-block=empty"
        ])));
        let init: Vec<OsString> = ["n42-node", "init", "--chain", "dev"]
            .iter()
            .map(OsString::from)
            .collect();
        assert!(!pending_block_set_by_operator(&init));
        let bad: Vec<OsString> = ["n42-node", "node", "--no-such-flag"]
            .iter()
            .map(OsString::from)
            .collect();
        assert!(!pending_block_set_by_operator(&bad));
    }

    /// Profile 1: the default becomes `empty`; `empty` and `none` stay; an
    /// explicit `full` is refused, naming the flag.
    #[test]
    fn profile1_runs_an_empty_pending_block_and_refuses_full() {
        let chain = profile1_genesis();
        assert_eq!(run(&chain, &[]).unwrap(), PendingBlockKind::Empty);
        assert_eq!(
            run(&chain, &["--http", "--http.api", "eth"]).unwrap(),
            PendingBlockKind::Empty
        );
        assert_eq!(
            run(&chain, &["--rpc.pending-block", "empty"]).unwrap(),
            PendingBlockKind::Empty
        );
        assert_eq!(
            run(&chain, &["--rpc.pending-block", "none"]).unwrap(),
            PendingBlockKind::None
        );
        for extra in [
            &["--rpc.pending-block", "full"][..],
            &["--rpc.pending-block=full"][..],
            &["--rpc.pending-block", "FULL"][..],
        ] {
            let error = run(&chain, extra).expect_err(&format!("{extra:?}"));
            let text = error.to_string();
            assert!(
                text.contains("refusing `--rpc.pending-block full` on a Profile-1 chain"),
                "{text}"
            );
        }
    }

    /// Any other chain keeps reth's default (`full`) and the operator's
    /// choice, `full` included.
    #[test]
    fn other_chains_are_unchanged() {
        assert_eq!(run("dev", &[]).unwrap(), PendingBlockKind::Full);
        for (value, kind) in [
            ("full", PendingBlockKind::Full),
            ("empty", PendingBlockKind::Empty),
            ("none", PendingBlockKind::None),
        ] {
            assert_eq!(run("dev", &["--rpc.pending-block", value]).unwrap(), kind);
        }
    }

    /// Commands other than `node` are untouched on Profile 1.
    #[test]
    fn other_commands_pass_on_profile1() {
        let chain = profile1_genesis();
        let mut cli = Cli::<N42ChainSpecParser>::try_parse_from([
            "n42-node", "db", "--chain", &chain, "stats",
        ])
        .expect("parses");
        let genesis = cli.command.chain_spec().expect("chain").genesis.clone();
        profile1_pending_block(&mut cli.command, &genesis, false).unwrap();
    }
}
