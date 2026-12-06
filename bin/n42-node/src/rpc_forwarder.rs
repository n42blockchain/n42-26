//! mx7702 (B1): n42-node refuses reth's `--rpc.forwarder`.
//!
//! With a forwarder configured, reth's `eth_sendRawTransaction` sends the
//! transaction to the forwarder first and answers with the forwarder's hash;
//! the local pool admission that follows has its result discarded
//! (`send_pool_transaction` in reth's `rpc/src/eth/helpers/transaction.rs`).
//! A client can then hold a hash for a transaction this node's pool refused
//! (an EIP-7702 delegated sender's second in-flight transaction, for one),
//! which is the "hash without progress" failure class the mx7702 round
//! tests for. n42 propagates admitted transactions itself (gossip on Profile
//! 1, forward to the leader elsewhere), so the forwarder has no use here.

use reth_cli::chainspec::ChainSpecParser;
use reth_ethereum_cli::Commands;

/// Refuses `node` started with `--rpc.forwarder`. Other commands do not
/// serve RPC and are unchanged.
pub(crate) fn refuse_rpc_forwarder<C, Ext, SubCmd>(
    command: &Commands<C, Ext, SubCmd>,
) -> eyre::Result<()>
where
    C: ChainSpecParser,
    Ext: clap::Args + std::fmt::Debug,
    SubCmd: clap::Subcommand + std::fmt::Debug,
{
    if let Commands::Node(node) = command
        && let Some(url) = &node.rpc.rpc_forwarder
    {
        eyre::bail!(
            "refusing `--rpc.forwarder {url}`: with it, eth_sendRawTransaction answers with the \
             forwarder's hash whatever this node's transaction pool decides, so a client can \
             hold a hash for a transaction no pool admitted; n42-node propagates admitted \
             transactions itself (gossip or forward to the leader). Remove the flag"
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

    fn verdict(args: &[&str]) -> eyre::Result<()> {
        let cli = Cli::<N42ChainSpecParser>::try_parse_from(
            std::iter::once("n42-node").chain(args.iter().copied()),
        )
        .unwrap_or_else(|error| panic!("{args:?}: {error}"));
        refuse_rpc_forwarder(&cli.command)
    }

    /// `node --rpc.forwarder` (and its alias) is refused, naming the flag.
    #[test]
    fn node_with_a_forwarder_is_refused() {
        for flag in ["--rpc.forwarder", "--rpc-forwarder"] {
            let error = verdict(&["node", "--chain", "dev", flag, "http://127.0.0.1:8545"])
                .expect_err(flag);
            let text = error.to_string();
            assert!(
                text.contains("refusing `--rpc.forwarder http://127.0.0.1:8545/`"),
                "{text}"
            );
            assert!(text.contains("forwarder's hash"), "{text}");
        }
    }

    /// Without the flag, `node` and the other commands start as before.
    #[test]
    fn node_without_a_forwarder_and_other_commands_pass() {
        verdict(&["node", "--chain", "dev"]).unwrap();
        verdict(&[
            "node",
            "--chain",
            "dev",
            "--http",
            "--http.api",
            "eth,txpool",
        ])
        .unwrap();
        verdict(&["init", "--chain", "dev"]).unwrap();
        verdict(&["db", "--chain", "dev", "stats"]).unwrap();
    }
}
