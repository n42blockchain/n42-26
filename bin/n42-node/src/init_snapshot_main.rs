//! `n42-init-snapshot`: initialise an empty Reth datadir at a checkpoint.
//!
//! Two modes:
//!
//! - **CP1** (`--bundle DIR`, Profile-1 genesis only): a committed pivot P
//!   from an `n42-cp1-bundle/1` or `/2` directory (n42-rs
//!   `docs/CP1_CHECKPOINT_START.md`). Every file is verified before anything
//!   is written (see `cp1.rs`): the manifest, the Commit QC under the genesis
//!   validator set, the header chain, the FMT_03 tree's recomputed root
//!   against header(P+1).stateRoot, and every row of the state dump against
//!   that tree. No `N42_GOV5_*` variable and no trust switch is involved; a
//!   Profile-1 forbidden variable in the environment refuses the run. Then
//!   the execution layer is written at P (real headers for the 255 below P,
//!   for `BLOCKHASH`), and beside it, in the node's data directory, the QMDB
//!   base at P, P's executed fields (carried by header P+1), the native
//!   headers, and `cp1-anchor.json` with q.
//!
//! - **gov5 applied head** (`--header --state --expected-hash
//!   --genesis-range --genesis-hash`, chain 94): gov5's `n42-reth-state-dump`
//!   output, plus the 255 headers below the head (`--ancestor-headers`),
//!   which `BLOCKHASH` may ask for. Without them the init is refused before
//!   the datadir is touched, unless `--allow-missing-ancestor-headers` says
//!   that this datadir is for a node that does not vote: it stops for good at
//!   the first block that asks for a hash it lacks, and a node that may vote
//!   refuses to start on it (`n42_node::header_window`).
//!
//! A gov5 chain that was seeded by replay-v2 (chain 94: 13.5 million blocks of
//! folded mainnet state, empty bodies) cannot be re-executed from block zero,
//! so a Rust member starts from a state snapshot instead. Reth's own
//! `init-state --without-evm` almost serves: it writes dummy headers below the
//! head, the head header, and the state, but it recomputes an Ethereum Merkle
//! root and refuses a header whose `stateRoot` is a QMDB root, and it decodes
//! the head header with alloy, which rejects gov5's native shape. This tool
//! does the same work with the gov5 header codec and the QMDB root taken from
//! the dump's own `{"root": …}` line, checked against the header and, when the
//! caller supplies the authenticated genesis range, against block zero.

#[path = "chainspec_parser.rs"]
mod chainspec_parser;
mod cp1;
mod cp1_anchor;
mod cp1_import;
#[cfg(test)]
mod stored_view;

use alloy_genesis::GenesisAccount;
use alloy_primitives::{Address, B256, U256, keccak256};
use clap::Parser;
use n42_consensus::{Gov5NativeHeader, remember_gov5_native_header};
use n42_network::decode_finalized_range_stream;
use n42_node::N42Node;
use n42_node::header_window::blockhash_window;
use n42_node::qmdb_state::{gov5_qmdb_genesis_tree, gov5_replay_execution_genesis};
use reth_chainspec::EthChainSpec;
use reth_cli_commands::common::{AccessRights, Environment, EnvironmentArgs};
use reth_db::DatabaseEnv;
use reth_db_api::{
    cursor::{DbCursorRO, DbCursorRW},
    table::{DupSort, Table},
    tables,
    transaction::{DbTx, DbTxMut},
};
use reth_node_builder::NodeTypesWithDBAdapter;
use reth_primitives_traits::SealedHeader;
use reth_primitives_traits::{Account, Bytecode, StorageEntry};
use reth_provider::{
    BlockHashReader, BlockNumReader, BlockWriter, ChainSpecProvider, DBProvider,
    DatabaseProviderFactory, ProviderFactory, RocksDBProviderFactory, StageCheckpointWriter,
    StaticFileProviderFactory, StaticFileWriter, providers::StaticFileProviderBuilder,
};
use reth_stages_types::{StageCheckpoint, StageId};
use reth_static_file_types::StaticFileSegment;
use reth_storage_api::{ChainStateBlockWriter, StorageSettingsCache};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Parser)]
#[command(
    name = "n42-init-snapshot",
    about = "Initialise an empty Reth datadir at a checkpoint: a Profile-1 CP1 bundle, or a gov5 chain's applied head"
)]
struct Args {
    #[command(flatten)]
    env: EnvironmentArgs<chainspec_parser::N42ChainSpecParser>,
    /// A CP1 bundle directory (`n42-cp1-bundle/1` or `/2`): Profile-1 chains
    /// only.
    #[arg(
        long,
        value_name = "DIR",
        conflicts_with_all = [
            "header",
            "state",
            "expected_hash",
            "genesis_range",
            "genesis_hash",
            "ancestor_headers",
            "allow_missing_ancestor_headers"
        ]
    )]
    bundle: Option<PathBuf>,
    /// CP1: the node's data directory (`N42_DATA_DIR`), which receives the
    /// QMDB base, the executed fields, the native headers and
    /// `cp1-anchor.json`. Defaults to the Reth datadir.
    #[arg(long, value_name = "DIR", requires = "bundle")]
    n42_data_dir: Option<PathBuf>,
    /// gov5's canonical header RLP for the applied head (raw or hex).
    #[arg(long, required_unless_present = "bundle")]
    header: Option<PathBuf>,
    /// gov5's canonical header RLPs below the head, one hex string per line,
    /// in any order: every block from max(1, N-255) to N-1 for head N. Each
    /// must re-encode to itself and they must link up to the head's parent
    /// hash; headers outside that range are ignored. A block after the head
    /// may ask for their hashes (BLOCKHASH), so without this file the init is
    /// refused.
    #[arg(long, value_name = "FILE")]
    ancestor_headers: Option<PathBuf>,
    /// Initialise without the headers below the head. The datadir stops for
    /// good at the first block that asks for one of their hashes (BLOCKHASH);
    /// a node that may vote refuses to start on it until its head is 255
    /// blocks past the imported one. Only for a node that does not vote.
    #[arg(long, conflicts_with = "ancestor_headers")]
    allow_missing_ancestor_headers: bool,
    /// gov5's reth init-state JSONL: a `{"root": …}` line followed by one
    /// account per line.
    #[arg(long, required_unless_present = "bundle")]
    state: Option<PathBuf>,
    /// The head's block hash as gov5 records it; refuses a header that does
    /// not hash to it.
    #[arg(long, required_unless_present = "bundle")]
    expected_hash: Option<B256>,
    /// Authenticated gov5 genesis range (block zero). Binds Reth's block zero
    /// to gov5's genesis header and checks the configured alloc against its
    /// QMDB state root.
    #[arg(long, required_unless_present = "bundle")]
    genesis_range: Option<PathBuf>,
    /// The chain's genesis hash, which the genesis range must authenticate.
    #[arg(long, required_unless_present = "bundle")]
    genesis_hash: Option<B256>,
    /// Accounts written per database transaction.
    #[arg(long, default_value_t = 50_000)]
    chunk: usize,
}

fn read_header(path: &Path) -> eyre::Result<Vec<u8>> {
    let bytes = std::fs::read(path)?;
    if let Ok(text) = std::str::from_utf8(&bytes)
        && let Ok(decoded) = hex::decode(text.trim().trim_start_matches("0x"))
    {
        return Ok(decoded);
    }
    Ok(bytes)
}

fn main() -> eyre::Result<()> {
    let args = Args::parse();
    // V14-4: a Profile-1 genesis takes the same environment allowlist as a
    // node start, before any datadir is opened.
    if n42_chainspec::profile1::resolve_genesis_profile(&args.env.chain.genesis)
        .map_err(|error| eyre::eyre!("refusing to start: {error}"))?
        .is_some()
    {
        n42_chainspec::profile1::refuse_profile1_env()
            .map_err(|error| eyre::eyre!("refusing to start: {error}"))?;
    }
    let runner = reth_cli_runner::CliRunner::try_default_runtime()?;
    let runtime = runner.runtime();
    let env_names = std::env::vars_os()
        .filter_map(|(name, _)| name.into_string().ok())
        .collect::<Vec<_>>();
    run(args, runtime, &env_names)
}

fn run(args: Args, runtime: reth_tasks::Runtime, env_names: &[String]) -> eyre::Result<()> {
    let profile1 = n42_chainspec::profile1::genesis_declares_profile(&args.env.chain.genesis);
    match (&args.bundle, profile1) {
        (Some(_), _) => cp1_init(args, runtime, env_names).map(|_| ()),
        (None, true) => Err(eyre::eyre!(
            "a Profile-1 chain starts at a checkpoint only from a CP1 bundle (--bundle)"
        )),
        (None, false) => gov5_init(args, runtime),
    }
}

/// The QMDB branch checkpoint the node opens (`main.rs`).
const QMDB_CHECKPOINT: &str = "gov5_qmdb_branches.bin";

/// Refuses a node directory that holds anything a node or an import writes. One that is
/// not there yet is empty; one that cannot be read is refused.
fn refuse_used_node_dir(dir: &Path) -> eyre::Result<()> {
    use n42_consensus_service::first_start::FIRST_START_NAME;
    use n42_consensus_service::given_floor::{IMPORTED_NAMES, NODE_STATE_NAMES, first_file_of};
    match first_file_of(dir, &[NODE_STATE_NAMES, IMPORTED_NAMES, &[FIRST_START_NAME]]) {
        Ok(None) => Ok(()),
        Ok(Some(name)) => Err(eyre::eyre!(
            "the node data directory {} already holds {name}; CP1 init needs an empty one",
            dir.display()
        )),
        Err(error) => Err(eyre::eyre!(
            "the node data directory {}: {error}",
            dir.display()
        )),
    }
}

/// CP1 writes into a datadir whose stores do not exist yet.
fn refuse_used_stores(stores: &[PathBuf]) -> eyre::Result<()> {
    for dir in stores {
        if std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some()) {
            return Err(eyre::eyre!(
                "the datadir already holds {}; CP1 init needs an empty one",
                dir.display()
            ));
        }
    }
    Ok(())
}

/// Where the tests kill an import.
fn import_step(_done: &str) {
    #[cfg(test)]
    tests::kill_at(_done);
}

/// What a CP1 init wrote, for tests.
#[derive(Debug)]
#[cfg_attr(not(test), allow(dead_code))]
struct Cp1Written {
    anchor: cp1_anchor::Cp1Anchor,
    node_dir: PathBuf,
}

fn cp1_init(
    args: Args,
    runtime: reth_tasks::Runtime,
    env_names: &[String],
) -> eyre::Result<Cp1Written> {
    let bundle = args.bundle.clone().expect("checked by run");
    let started = std::time::Instant::now();
    let chain = cp1::Cp1Chain::from_genesis(&args.env.chain.genesis)?;
    cp1::refuse_forbidden_env(env_names)?;
    if args.env.chain.genesis_hash() != chain.genesis_hash
        || args.env.chain.chain().id() != chain.chain_id
    {
        return Err(eyre::eyre!(
            "the chain spec has chain {} genesis {}, the Profile-1 genesis file gives chain {} genesis {}",
            args.env.chain.chain().id(),
            args.env.chain.genesis_hash(),
            chain.chain_id,
            chain.genesis_hash
        ));
    }
    println!(
        "genesis: chain {} genesis {} (computed from the genesis file), {} validators",
        chain.chain_id,
        chain.genesis_hash,
        chain.validators.len()
    );

    // Everything is verified before anything is written.
    let verified = cp1::verify_bundle(&bundle, &chain)?;
    println!(
        "bundle: {} manifest verified, every listed sha256 matches",
        verified.manifest.format
    );
    for line in [
        verified.manifest.ignored_parts_line(&bundle),
        verified.manifest.next_state_root_line(),
    ]
    .into_iter()
    .flatten()
    {
        println!("{line}");
    }
    if let Some(codes) = verified.codes {
        println!(
            "bundle: {} holds {codes} codes, exactly those the live accounts name",
            cp1::CODES
        );
    }
    let anchor = &verified.anchor;
    let pivot = (anchor.pivot.number(), anchor.pivot.hash);
    let root = anchor.post_state_root();
    println!(
        "bundle: pivot {} {}, state root {root} certified by a Commit QC (view {}) on block {} {}",
        pivot.0, pivot.1, anchor.qc_view, anchor.qc_block.0, anchor.qc_block.1
    );
    println!(
        "bundle: headers {}..={} linked, {} live QMDB keys ({} tombstones, {} dead twigs), {} accounts and {} slots each a leaf; empty-account leaves: {}, {} with a dump row, {} without",
        anchor.lowest,
        anchor.qc_block.0,
        verified.tree.len(),
        verified.counts.tombstones,
        verified.counts.dead_twigs,
        verified.accounts,
        verified.slots,
        verified.dump.empty_leaves,
        verified.dump.empty_rows,
        verified.dump.empty_without_row()
    );
    println!(
        "q = {} (highest verified certificate view in the bundle; a vote floor must be >= {}, and also above every view that its key may ever have signed in, Timeouts included)",
        anchor.q,
        anchor.q + 2
    );
    match verified.next_block.as_ref() {
        Some(raw) => println!(
            "bundle: {} is block {} {}, its body bound to the header (tx root, rewards root, no verifiers), {} bytes",
            cp1::NEXT_BLOCK,
            anchor.next.number(),
            anchor.next.hash,
            raw.len()
        ),
        None => {
            if bundle.join(cp1::NEXT_BLOCK).exists() {
                println!(
                    "warning: the bundle holds {} but its manifest does not list it; the file is not part of the bundle and is ignored",
                    cp1::NEXT_BLOCK
                );
            }
            println!(
                "bundle: no {}; block {} comes from a peer",
                cp1::NEXT_BLOCK,
                anchor.next.number()
            );
        }
    }

    let data_dir = args
        .env
        .datadir
        .clone()
        .resolve_datadir(args.env.chain.chain());
    let datadir = data_dir.data_dir().to_path_buf();
    let node_dir = args.n42_data_dir.clone().unwrap_or_else(|| datadir.clone());
    let marked = [datadir.as_path(), node_dir.as_path()];
    let stores = [data_dir.db(), data_dir.static_files(), data_dir.rocksdb()];
    // Settled before anything is written: a directory in use gets no marker.
    cp1_import::refuse_unfinished_import(&marked)?;
    refuse_used_node_dir(&node_dir)?;
    refuse_used_stores(&stores)?;
    for dir in marked {
        cp1_import::create_dir_synced(dir)?;
    }
    // Held until everything is written: no node starts on a half-written
    // directory, and nothing is written beside a running one.
    let _held = n42_consensus_service::dir_lock::take(&node_dir)?;
    // Once more: nobody else writes here from now on.
    refuse_used_node_dir(&node_dir)?;
    let unfinished = cp1_import::Unfinished::mark(&marked)?;
    import_step("marked");
    let env = args
        .env
        .init::<N42Node>(AccessRights::RW, runtime.clone())?;
    let last = env.provider_factory.last_block_number()?;
    let provider_factory = start_files_at(env, pivot.0 - anchor.ancestors.len() as u64, runtime)?;
    import_step("datadir opened");

    // The chain: dummy headers below max(P-255, 1), the real headers
    // above, block P, and every stage checkpointed at P.
    {
        let provider_rw = provider_factory.database_provider_rw()?;
        if last != 0 {
            return Err(eyre::eyre!(
                "the datadir is at block {last}; CP1 init needs a datadir without blocks"
            ));
        }
        // Each real header also gets empty body indices: reth reads a header
        // for RPC as a block (CP1 section 7 serves the real headers from
        // `headersFrom`), and the history below P has no transactions. The
        // dummies get none, so nothing reads them as blocks.
        for ancestor in &anchor.ancestors {
            provider_rw.tx_ref().put::<tables::BlockBodyIndices>(
                ancestor.number(),
                reth_db_api::models::StoredBlockBodyIndices {
                    first_tx_num: 0,
                    tx_count: 0,
                },
            )?;
        }
        write_chain_at(
            &provider_rw,
            anchor
                .ancestors
                .iter()
                .map(|ancestor| (&ancestor.header.header, ancestor.hash)),
            SealedHeader::new(anchor.pivot.header.header.clone(), pivot.1),
        )?;
        // P is committed (its Commit QC is the anchor) and its state is the
        // bundle's: the node answers `safe` and `finalized` with P from its
        // first boot, before any forkchoice update. Both keys are written:
        // reth reads the finalized number as the first ChainState entry.
        provider_rw.save_safe_block_number(pivot.0)?;
        provider_rw.save_finalized_block_number(pivot.0)?;
        // No state history below P: historical reads at P and above must
        // take an unchanged key from plain state, not as never written.
        n42_node::cp1_history::mark_history_from_snapshot(&provider_rw, pivot.0)?;
        provider_factory.static_file_provider().commit()?;
        provider_rw.commit()?;
    }
    import_step("chain");
    fill_empty_changesets(&provider_factory, pivot.0)?;
    {
        let provider = provider_factory.database_provider_ro()?;
        let stored = provider.block_hash(pivot.0)?;
        if stored != Some(pivot.1) {
            return Err(eyre::eyre!(
                "canonical hash for block {} is {stored:?} after setup, expected {}",
                pivot.0,
                pivot.1
            ));
        }
    }
    println!(
        "execution layer: block {} {} with {} real headers below it",
        pivot.0,
        pivot.1,
        anchor.ancestors.len()
    );

    // The state, each row checked against the tree again as it is written.
    let (accounts, slots) = {
        let mut check = cp1::DumpCheck::new(&verified.tree);
        let (accounts, slots) = import_state(
            &provider_factory,
            &bundle.join(cp1::STATE),
            root,
            verified.manifest.dump_form(),
            args.chunk,
            |line| check.row(&line.address, &line.account),
        )?;
        let counts = check.finish()?;
        println!(
            "state: empty-account leaves {}, {} with a dump row (written as empty accounts), {} without",
            counts.empty_leaves,
            counts.empty_rows,
            counts.empty_without_row()
        );
        (accounts, slots)
    };
    println!("state: {accounts} accounts, {slots} slots written");
    import_step("state");
    // Cutover gate: what was written equals the export's counters.
    for line in cp1::check_manifest_counts(
        &verified.manifest,
        &cp1::DumpCounts {
            accounts,
            slots,
            ..verified.dump
        },
        verified.tree.len() as u64,
    )? {
        println!("state: manifest {line}");
    }

    // Beside the execution layer, in the node's data directory.
    let base = n42_node::qmdb_state_root::base_file_path(&node_dir.join(QMDB_CHECKPOINT));
    let written = write_qmdb_base(&base, &verified.tree, &chain, pivot, root)?;
    let next_slot = verified.tree.next_slot();
    drop(verified.tree);
    check_qmdb_base(&written, pivot, root, next_slot)?;
    import_step("base written");
    std::fs::rename(&written, &base)?;
    import_step("base");
    println!("QMDB base at block {} -> {}", pivot.0, base.display());

    let fields = n42_consensus::ExecutedFields::carried_by(&anchor.next.header.header);
    n42_consensus::executed_fields::ExecutedFieldsRegistry::open(
        &node_dir.join("executed_fields.log"),
        chain.genesis_hash,
    )?
    .insert(pivot.1, fields)?;
    import_step("executed fields");

    let (store, _) = n42_consensus_service::native_header_store::NativeHeaderStore::open(
        node_dir.join(n42_consensus_service::native_header_store::NATIVE_HEADER_STORE_FILE),
    )?;
    // devlog-283: the certified headers P+2..=Q too, so a node seeding its
    // committed head from an anchor QC above P+1 knows Q at start (P+1 is
    // stored by its import at start, as before).
    store.append_batch(
        anchor
            .ancestors
            .iter()
            .chain(std::iter::once(&anchor.pivot))
            .chain(anchor.above_next.iter())
            .map(|header| (header.number(), header.raw.as_slice())),
    )?;

    import_step("headers");

    // Block P+1 with its verified body (next-block amendment, rule 4): the
    // node executes it at start through its authorized catch-up import, so
    // no peer must still hold P+1. Written before the record.
    if let Some(raw) = verified.next_block.as_deref() {
        let path = cp1_anchor::write_next_block(&node_dir, raw)?;
        println!(
            "next block: block {} {} with its body ({} bytes) -> {}",
            anchor.next.number(),
            anchor.next.hash,
            raw.len(),
            path.display()
        );
    }

    import_step("next block");

    let record = cp1_anchor::Cp1Anchor {
        format: cp1_anchor::CP1_ANCHOR_FORMAT.to_owned(),
        chain_id: chain.chain_id,
        genesis_hash: chain.genesis_hash,
        pivot_number: pivot.0,
        pivot_hash: pivot.1,
        post_state_root: root,
        anchor_block_number: anchor.qc_block.0,
        anchor_block_hash: anchor.qc_block.1,
        anchor_qc_view: anchor.qc_view,
        q: anchor.q,
        next_block_hash: Some(anchor.next.hash),
        anchor_qc: Some(serde_json::Value::String(
            alloy_primitives::hex::encode_prefixed(
                n42_network::h2_wire::encode_h2_qc(&anchor.qc)
                    .map_err(|error| eyre::eyre!("encoding the anchor QC: {error}"))?,
            ),
        )),
    };
    let path = record.write(&node_dir)?;
    if cp1_anchor::Cp1Anchor::read(&node_dir)?.as_ref() != Some(&record) {
        return Err(eyre::eyre!(
            "{} does not read back as written",
            path.display()
        ));
    }
    import_step("record");

    // The stores are closed and everything is on disk before the directories
    // lose their markers: only then may a node start on them.
    drop(store);
    drop(provider_factory);
    unfinished.finish(&stores, import_step)?;
    println!(
        "CP1 init done: block {} {} root {root}, q = {}, record {} ({:.0?})",
        pivot.0,
        pivot.1,
        anchor.q,
        path.display(),
        started.elapsed()
    );
    Ok(Cp1Written {
        anchor: record,
        node_dir,
    })
}

type Factory = ProviderFactory<NodeTypesWithDBAdapter<N42Node, DatabaseEnv>>;

/// Lets the static files of an empty datadir go on in the file of the block
/// below `lowest`, the first real header, with nothing between it and block
/// zero: no file and no placeholder. That block is the one placeholder left.
///
/// Reth keeps one open writer a segment, and after the genesis it stands in
/// the first file; so the files are opened again.
fn start_files_at(
    env: Environment<N42Node>,
    lowest: u64,
    runtime: reth_tasks::Runtime,
) -> eyre::Result<Factory> {
    let factory = env.provider_factory;
    let files = factory.static_file_provider();
    let Some(first) = lowest.checked_sub(1) else {
        return Ok(factory);
    };
    let first_file = |segment| files.find_fixed_range(segment, first).start() == 0;
    let segments: Vec<_> = StaticFileSegment::iter()
        .filter(|segment| files.get_highest_static_file_block(*segment) == Some(0))
        .filter(|segment| !first_file(*segment))
        .collect();
    if segments.is_empty() {
        return Ok(factory);
    }
    drop(files);
    let (chain, rocksdb) = (factory.chain_spec(), factory.rocksdb_provider());
    let db = factory.db_ref().clone();
    drop(factory);
    let config = &env.config;
    let files = StaticFileProviderBuilder::read_write(env.data_dir.static_files())
        .with_blocks_per_file_for_segments(
            &config
                .static_files
                .blocks_per_file_with_pruning(config.prune.segments.receipts),
        )
        .build::<n42_tx_types::N42Primitives>()?;
    for segment in segments {
        let mut writer = files.get_writer(first, segment)?;
        if segment.is_headers() {
            let placeholder = alloy_consensus::Header {
                number: first,
                ..Default::default()
            };
            writer.user_header_mut().set_block_range(first, first);
            writer.append_header_direct(&placeholder, U256::ZERO, &B256::ZERO)?;
        } else {
            writer.initialize_pruned_anchor(first)?;
        }
    }
    files.commit()?;
    Ok(ProviderFactory::new(
        db,
        chain,
        files,
        rocksdb,
        Default::default(),
        runtime,
    )?)
}

/// Writes the chain of an empty datadir up to `head`: placeholder headers with
/// the hash zero from where the files end, the real `ancestors` (ascending,
/// ending at the head's parent; may be empty) with their hashes, the head as an empty block,
/// and every stage checkpointed there. The caller commits.
///
/// The ancestors are found by hash too; the placeholders stay unindexed.
fn write_chain_at<'a, P>(
    provider_rw: &P,
    ancestors: impl ExactSizeIterator<Item = (&'a alloy_consensus::Header, B256)> + Clone,
    head: SealedHeader,
) -> eyre::Result<()>
where
    P: DBProvider<Tx: DbTxMut>
        + StaticFileProviderFactory<Primitives = n42_tx_types::N42Primitives>
        + BlockWriter<Block = n42_tx_types::Block>
        + StageCheckpointWriter,
{
    let number = head.number;
    let lowest = number - ancestors.len() as u64;
    let sf = provider_rw.static_file_provider();
    for segment in [
        StaticFileSegment::Transactions,
        StaticFileSegment::Receipts,
        StaticFileSegment::TransactionSenders,
    ] {
        if sf.get_highest_static_file_block(segment).is_none() {
            continue;
        }
        let mut writer = sf.latest_writer(segment)?;
        for block in writer.next_block_number()..number {
            writer.increment_block(block)?;
        }
    }
    {
        let mut writer = sf.latest_writer(StaticFileSegment::Headers)?;
        for number in writer.next_block_number()..lowest {
            writer.append_header(
                &alloy_consensus::Header {
                    number,
                    ..Default::default()
                },
                &B256::ZERO,
            )?;
        }
        for (header, hash) in ancestors.clone() {
            writer.append_header(header, &hash)?;
        }
    }
    for (header, hash) in ancestors {
        provider_rw
            .tx_ref()
            .put::<tables::HeaderNumbers>(hash, header.number)?;
    }
    let block = reth_primitives_traits::SealedBlock::<n42_tx_types::Block>::from_sealed_parts(
        head,
        Default::default(),
    )
    .try_recover()
    .map_err(|error| eyre::eyre!("{error}"))?;
    provider_rw.insert_block(&block)?;
    sf.latest_writer(StaticFileSegment::Receipts)?
        .increment_block(number)?;
    for stage in StageId::ALL {
        provider_rw.save_stage_checkpoint(stage, StageCheckpoint::new(number))?;
    }
    Ok(())
}

/// The leaf-form base file the node opens at a CP1 start: the verified tree
/// at P, labelled with the chain and P (temporary file, fsync, rename).
fn write_qmdb_base(
    path: &Path,
    tree: &n42_twig_core::qmdb_leaf_tree::QmdbLeafTree,
    chain: &cp1::Cp1Chain,
    pivot: (u64, B256),
    root: B256,
) -> eyre::Result<PathBuf> {
    let tmp = path.with_extension("qmdb.tmp");
    let file = File::create(&tmp)?;
    let mut writer = std::io::BufWriter::with_capacity(1 << 20, file);
    tree.write_leaf_form_v2(
        &mut writer,
        chain.chain_id,
        &chain.genesis_hash.0,
        pivot.0,
        &pivot.1.0,
        &root.0,
    )
    .map_err(|error| eyre::eyre!("QMDB base: {error}"))?;
    writer
        .into_inner()
        .map_err(|error| eyre::eyre!("QMDB base: {error}"))?
        .sync_all()?;
    Ok(tmp)
}

/// Reads the written base from disk as a node start does: its block, its root
/// and its append position are the bundle's. It gets its name only then. (A
/// start compares the block and the root again, not the append position.)
fn check_qmdb_base(
    path: &Path,
    pivot: (u64, B256),
    root: B256,
    next_slot: u64,
) -> eyre::Result<()> {
    let started = std::time::Instant::now();
    let file = std::io::BufReader::with_capacity(1 << 20, File::open(path)?);
    let (mut tree, header) =
        n42_twig_core::qmdb_leaf_tree::QmdbLeafTree::read_leaf_form_v2(file)
            .map_err(|error| eyre::eyre!("QMDB base {}: {error}", path.display()))?;
    let found = (
        header.block_number,
        B256::from(header.block_hash),
        B256::from(tree.root()),
        tree.next_slot(),
    );
    if found != (pivot.0, pivot.1, root, next_slot) {
        return Err(eyre::eyre!(
            "the QMDB base {} reads back as block {} {} root {} next slot {}, the bundle has block {} {} root {root} next slot {next_slot}; use a new datadir",
            path.display(),
            found.0,
            found.1,
            found.2,
            found.3,
            pivot.0,
            pivot.1
        ));
    }
    println!(
        "QMDB base read back by this import, before a start: root {root}, next slot {next_slot} ({} ms)",
        started.elapsed().as_millis()
    );
    Ok(())
}

/// The dummy chain fills only the body segments. The changeset segments
/// must reach the head as well: the history invariants compare their tip
/// with the index-history stage checkpoints and demand an unwind to block
/// zero otherwise. A snapshot has no changes below its head, so every block
/// up to and including the head gets an empty changeset.
fn fill_empty_changesets<PF>(provider_factory: &PF, number: u64) -> eyre::Result<()>
where
    PF: StaticFileProviderFactory,
{
    let static_file_provider = provider_factory.static_file_provider();
    for segment in [
        StaticFileSegment::AccountChangeSets,
        StaticFileSegment::StorageChangeSets,
    ] {
        let mut writer = static_file_provider.latest_writer(segment)?;
        let from = writer.next_block_number();
        for block in from..=number {
            match segment {
                StaticFileSegment::AccountChangeSets => {
                    writer.append_account_changeset(Vec::new(), block)?
                }
                _ => writer.append_storage_changeset(Vec::new(), block)?,
            }
        }
        println!("static files: {segment:?} filled with empty changesets {from}..={number}");
    }
    static_file_provider.commit()?;
    Ok(())
}

/// Makes the state tables hold exactly the rows of a state dump, written in
/// chunks: the dump's root line must be `root`; `check` sees every row before
/// it is written. Returns (accounts, non-zero slots).
///
/// Reth's `insert_state` also writes changesets and history for the block,
/// which the static-file changeset segments refuse for a block that is not
/// the next one after their (empty) dummy range. A snapshot has no history
/// below its head, so only the state tables the layout reads are written:
/// hashed accounts/storage (both layouts) and the plain tables (legacy
/// layout), plus bytecodes.
fn import_state<PF>(
    provider_factory: &PF,
    path: &Path,
    root: B256,
    form: cp1::DumpForm,
    chunk_size: usize,
    mut check: impl FnMut(&cp1::DumpLine) -> eyre::Result<()>,
) -> eyre::Result<(u64, u64)>
where
    PF: DatabaseProviderFactory,
    PF::Provider: StorageSettingsCache,
{
    let storage_v2 = provider_factory
        .database_provider_ro()?
        .cached_storage_settings()
        .storage_v2;
    clear_state_tables(provider_factory)?;
    println!(
        "state layout: {}",
        if storage_v2 {
            "v2 (hashed only)"
        } else {
            "v1 (plain + hashed)"
        }
    );
    let started = std::time::Instant::now();
    let mut accounts = 0_u64;
    let mut slots = 0_u64;
    let mut chunk: Vec<(Address, GenesisAccount)> = Vec::with_capacity(chunk_size);
    cp1::read_dump(path, root, form, |line| {
        check(&line)?;
        slots += line.account.storage.as_ref().map_or(0, |storage| {
            storage.values().filter(|v| **v != B256::ZERO).count() as u64
        });
        accounts += 1;
        chunk.push((line.address, line.account));
        if chunk.len() >= chunk_size {
            write_accounts(provider_factory, &mut chunk, storage_v2)?;
            println!(
                "state: {accounts} accounts, {slots} slots written ({:.0?})",
                started.elapsed()
            );
        }
        Ok(())
    })?;
    write_accounts(provider_factory, &mut chunk, storage_v2)?;
    check_state_tables(provider_factory, accounts, slots, storage_v2)?;
    Ok((accounts, slots))
}

/// Empties the state tables of both layouts and the trie tables, which the
/// genesis init filled from the allocation (the packed trie tables are the
/// same tables under another key type). Bytecodes stay: their key is their
/// hash. The history of block 0 stays too: it lies below the boundary that
/// `mark_history_from_snapshot` records.
fn clear_state_tables<PF>(provider_factory: &PF) -> eyre::Result<()>
where
    PF: DatabaseProviderFactory,
{
    let started = std::time::Instant::now();
    let provider_rw = provider_factory.database_provider_rw()?;
    let tx = provider_rw.tx_ref();
    tx.clear::<tables::HashedAccounts>()?;
    tx.clear::<tables::HashedStorages>()?;
    tx.clear::<tables::PlainAccountState>()?;
    tx.clear::<tables::PlainStorageState>()?;
    tx.clear::<tables::AccountsTrie>()?;
    tx.clear::<tables::StoragesTrie>()?;
    provider_rw.commit()?;
    println!(
        "state: tables cleared in {} ms",
        started.elapsed().as_millis()
    );
    Ok(())
}

/// The state tables hold exactly the rows of the dump: `accounts` accounts,
/// `slots` storage entries and one value per slot, in every table the layout
/// reads, and nothing in the plain tables of the hashed layout.
fn check_state_tables<PF>(
    provider_factory: &PF,
    accounts: u64,
    slots: u64,
    storage_v2: bool,
) -> eyre::Result<()>
where
    PF: DatabaseProviderFactory,
{
    let started = std::time::Instant::now();
    let provider = provider_factory
        .database_provider_ro()?
        .disable_long_read_transaction_safety();
    let tx = provider.tx_ref();
    let (plain_accounts, plain_slots) = if storage_v2 {
        (0, 0)
    } else {
        (accounts, slots)
    };
    for (table, rows, expected) in [
        (
            tables::HashedAccounts::NAME,
            tx.entries::<tables::HashedAccounts>()? as u64,
            accounts,
        ),
        (
            tables::PlainAccountState::NAME,
            tx.entries::<tables::PlainAccountState>()? as u64,
            plain_accounts,
        ),
        (
            tables::HashedStorages::NAME,
            count_slots::<tables::HashedStorages>(tx)?,
            slots,
        ),
        (
            tables::PlainStorageState::NAME,
            count_slots::<tables::PlainStorageState>(tx)?,
            plain_slots,
        ),
    ] {
        if rows != expected {
            return Err(eyre::eyre!(
                "{table} holds {rows} rows, the dump gives {expected}; use a new datadir"
            ));
        }
    }
    println!(
        "state: the tables hold exactly the rows of the dump: {accounts} accounts, {slots} slots, counted in {} ms",
        started.elapsed().as_millis()
    );
    Ok(())
}

/// The entries of a storage table, each slot of a key once.
fn count_slots<T>(tx: &impl DbTx) -> eyre::Result<u64>
where
    T: DupSort<Value = StorageEntry>,
    T::Key: PartialEq,
{
    let mut cursor = tx.cursor_dup_read::<T>()?;
    let mut rows = 0;
    let mut last: Option<(T::Key, B256)> = None;
    // Entries of one key are sorted by slot, so two values are neighbours.
    while let Some((key, entry)) = cursor.next()? {
        let slot = (key, entry.key);
        if last.as_ref() == Some(&slot) {
            return Err(eyre::eyre!(
                "{} holds two values for slot {} of {:?}; use a new datadir",
                T::NAME,
                slot.1,
                slot.0
            ));
        }
        last = Some(slot);
        rows += 1;
    }
    Ok(rows)
}

fn write_accounts<PF>(
    provider_factory: &PF,
    chunk: &mut Vec<(Address, GenesisAccount)>,
    storage_v2: bool,
) -> eyre::Result<()>
where
    PF: DatabaseProviderFactory,
{
    if chunk.is_empty() {
        return Ok(());
    }
    let provider_rw = provider_factory.database_provider_rw()?;
    let tx = provider_rw.tx_ref();
    let mut hashed_storage = tx.cursor_dup_write::<tables::HashedStorages>()?;
    let mut plain_storage = tx.cursor_dup_write::<tables::PlainStorageState>()?;
    for (address, genesis_account) in chunk.iter() {
        let bytecode_hash = match &genesis_account.code {
            Some(code) => {
                let bytecode = Bytecode::new_raw_checked(code.clone())
                    .map_err(|error| eyre::eyre!("invalid bytecode for {address}: {error}"))?;
                let hash = bytecode.hash_slow();
                if tx.get::<tables::Bytecodes>(hash)?.is_none() {
                    tx.put::<tables::Bytecodes>(hash, bytecode)?;
                }
                Some(hash)
            }
            None => None,
        };
        let account = Account {
            nonce: genesis_account.nonce.unwrap_or_default(),
            balance: genesis_account.balance,
            bytecode_hash,
        };
        let hashed_address = keccak256(address);
        tx.put::<tables::HashedAccounts>(hashed_address, account)?;
        if !storage_v2 {
            tx.put::<tables::PlainAccountState>(*address, account)?;
        }
        if let Some(storage) = &genesis_account.storage {
            for (&key, &value) in storage {
                let value = U256::from_be_bytes(value.0);
                if value.is_zero() {
                    continue;
                }
                hashed_storage.upsert(
                    hashed_address,
                    &StorageEntry {
                        key: keccak256(key),
                        value,
                    },
                )?;
                if !storage_v2 {
                    plain_storage.upsert(*address, &StorageEntry { key, value })?;
                }
            }
        }
    }
    drop(hashed_storage);
    drop(plain_storage);
    provider_rw.commit()?;
    chunk.clear();
    Ok(())
}

/// A gov5 header below the head, with its real hash.
struct Gov5Ancestor {
    raw: Vec<u8>,
    header: alloy_consensus::Header,
    hash: B256,
}

/// The ancestor headers of `--ancestor-headers` that the block after `head`
/// may ask for, ascending; none (with a warning) under
/// `--allow-missing-ancestor-headers`. Otherwise the init is refused.
fn gov5_ancestors(args: &Args, head: &Gov5NativeHeader) -> eyre::Result<Vec<Gov5Ancestor>> {
    let number = head.header.number;
    let window = blockhash_window(number);
    let (lowest, needed) = (*window.start(), number.saturating_sub(*window.start()));
    let Some(path) = &args.ancestor_headers else {
        if needed == 0 {
            return Ok(Vec::new());
        }
        if !args.allow_missing_ancestor_headers {
            return Err(missing_ancestors(
                "no --ancestor-headers file is given:",
                number,
                0,
                lowest,
            ));
        }
        println!(
            "WARNING: only 1 of the {} headers {lowest}..={number} that BLOCKHASH may ask for is known. If one of the next {needed} blocks asks for an older one, this datadir stops before that block for good: import a later head into a new datadir then. A node that may vote refuses to start on this datadir until its head is at block {} or above",
            needed + 1,
            number + 255
        );
        return Ok(Vec::new());
    };
    let ancestors = read_ancestors(path, head)?;
    println!(
        "ancestors: {needed} headers {lowest}..{number} linked to the head, every hash BLOCKHASH may ask for is known"
    );
    Ok(ancestors)
}

fn missing_ancestors(prefix: &str, head: u64, found: u64, missing: u64) -> eyre::Report {
    let lowest = *blockhash_window(head).start();
    eyre::eyre!(
        "{prefix} {found} of the {} headers {lowest}..={} below head {head} that BLOCKHASH may ask for are known (block {missing} is missing). A block that asks for a missing one would stop the node for good. Nothing was written. Export gov5's canonical header RLPs of that whole range, one hex string per line, and pass the file with --ancestor-headers; for a node that does not vote, --allow-missing-ancestor-headers goes on without them",
        head - lowest,
        head - 1
    )
}

fn read_ancestors(path: &Path, head: &Gov5NativeHeader) -> eyre::Result<Vec<Gov5Ancestor>> {
    let name = path.display();
    let number = head.header.number;
    let window = *blockhash_window(number).start()..number;
    let text = std::fs::read_to_string(path).map_err(|error| eyre::eyre!("{name}: {error}"))?;
    let mut headers = std::collections::HashMap::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let at = index + 1;
        let raw = hex::decode(line.trim_start_matches("0x"))
            .map_err(|error| eyre::eyre!("{name} line {at}: not a hex string: {error}"))?;
        let native = Gov5NativeHeader::decode(&raw).map_err(|error| {
            eyre::eyre!("{name} line {at}: does not decode as a gov5 header: {error}")
        })?;
        if native.encode() != raw {
            return Err(eyre::eyre!(
                "{name} line {at}: the header re-encodes differently; refusing to take its hash"
            ));
        }
        if window.contains(&native.header.number) {
            let hash = native.hash();
            headers.insert(
                hash,
                Gov5Ancestor {
                    raw,
                    header: native.header,
                    hash,
                },
            );
        }
    }
    let numbers: std::collections::HashSet<u64> = headers
        .values()
        .map(|ancestor| ancestor.header.number)
        .collect();
    if let Some(missing) = window.clone().find(|number| !numbers.contains(number)) {
        return Err(missing_ancestors(
            &format!("{name}:"),
            number,
            numbers.len() as u64,
            missing,
        ));
    }
    // Down from the head by parent hash: a header of another branch, or one
    // that was changed, is never reached.
    let mut ancestors = Vec::with_capacity(numbers.len());
    let mut parent = head.header.parent_hash;
    for block in window.clone().rev() {
        let ancestor = headers
            .remove(&parent)
            .filter(|ancestor| ancestor.header.number == block)
            .ok_or_else(|| {
                eyre::eyre!(
                    "{name}: broken link: block {} names the parent {parent}, and the file has no header of block {block} with that hash. {} of the {} headers {}..={} link up to head {number}. Nothing was written. Export gov5's canonical headers of the range again",
                    block + 1,
                    number - 1 - block,
                    numbers.len(),
                    window.start,
                    window.end - 1
                )
            })?;
        parent = ancestor.header.parent_hash;
        ancestors.push(ancestor);
    }
    ancestors.reverse();
    Ok(ancestors)
}

fn gov5_init(mut args: Args, runtime: reth_tasks::Runtime) -> eyre::Result<()> {
    let header_path = args.header.clone().expect("required by clap");
    let state_path = args.state.clone().expect("required by clap");
    let expected_hash = args.expected_hash.expect("required by clap");
    let genesis_range = args.genesis_range.clone().expect("required by clap");
    let genesis_hash = args.genesis_hash.expect("required by clap");

    let chain_id = args.env.chain.chain().id();
    let range_file = File::open(&genesis_range)?;
    let range = decode_finalized_range_stream(BufReader::new(range_file), chain_id, genesis_hash)
        .map_err(|error| eyre::eyre!("genesis range authentication failed: {error}"))?;
    let genesis_entry = range
        .entries()
        .first()
        .filter(|entry| entry.number() == 0 && entry.block_hash() == genesis_hash)
        .ok_or_else(|| eyre::eyre!("genesis range must start with authenticated block zero"))?;
    let native_root = B256::from(gov5_qmdb_genesis_tree(&args.env.chain.genesis)?.root());
    let replay_root = B256::from(
        gov5_qmdb_genesis_tree(&gov5_replay_execution_genesis(&args.env.chain.genesis))?.root(),
    );
    let genesis_state_root = genesis_entry.state_root();
    let genesis_profile = if native_root == genesis_state_root {
        "native"
    } else if replay_root == genesis_state_root {
        "replay-v2"
    } else {
        return Err(eyre::eyre!(
            "configured alloc produces QMDB roots {native_root} (native) / {replay_root} (replay-v2), but gov5 block zero commits {genesis_state_root}"
        ));
    };
    println!(
        "genesis: block 0 {genesis_hash} state root {genesis_state_root} reproduced by the {genesis_profile} alloc profile"
    );
    // Reth writes block zero from the chain spec; gov5's block zero carries a
    // QMDB state root and gov5's own field shape, so bind the spec to the
    // authenticated header and hash before the datadir is created.
    {
        let chain = Arc::make_mut(&mut args.env.chain);
        chain.genesis_header = SealedHeader::new(genesis_entry.header().clone(), genesis_hash);
    }

    let raw_header = read_header(&header_path)?;
    let native = Gov5NativeHeader::decode(&raw_header)
        .map_err(|error| eyre::eyre!("head header does not decode as a gov5 header: {error}"))?;
    if native.encode() != raw_header {
        return Err(eyre::eyre!(
            "head header re-encodes differently; refusing to seal it"
        ));
    }
    let hash = native.hash();
    if hash != expected_hash {
        return Err(eyre::eyre!(
            "head header hashes to {hash}, expected {expected_hash}"
        ));
    }
    remember_gov5_native_header(&raw_header);
    let number = native.header.number;
    let state_root = native.header.state_root;
    println!(
        "head: block {number} {hash} state root {state_root} mobile registry root {:?} timestamp {}",
        native.mobile_registry_root, native.header.timestamp
    );
    // Everything about the headers is settled before the datadir is touched.
    let ancestors = gov5_ancestors(&args, &native)?;
    for ancestor in &ancestors {
        remember_gov5_native_header(&ancestor.raw);
    }

    let env = args
        .env
        .init::<N42Node>(AccessRights::RW, runtime.clone())?;
    let last = env.provider_factory.last_block_number()?;
    let provider_factory = start_files_at(env, number - ancestors.len() as u64, runtime)?;

    {
        let provider_rw = provider_factory.database_provider_rw()?;
        if last == 0 && number > 0 {
            // No body indices for the ancestors: their bodies are unknown, so
            // nothing may read them as (empty) blocks.
            write_chain_at(
                &provider_rw,
                ancestors
                    .iter()
                    .map(|ancestor| (&ancestor.header, ancestor.hash)),
                SealedHeader::new(native.header.clone(), hash),
            )?;
            // No state history below the snapshot head (see cp1_history).
            n42_node::cp1_history::mark_history_from_snapshot(&provider_rw, number)?;
            provider_factory.static_file_provider().commit()?;
        } else if last != number {
            return Err(eyre::eyre!(
                "the datadir is at block {last}, the snapshot at {number}; init needs an empty datadir"
            ));
        }
        provider_rw.commit()?;
    }
    fill_empty_changesets(&provider_factory, number)?;
    {
        let provider = provider_factory.database_provider_ro()?;
        let stored = provider.block_hash(number)?;
        if stored != Some(hash) {
            return Err(eyre::eyre!(
                "canonical hash for block {number} is {stored:?} after setup, expected {hash}"
            ));
        }
        // Also on a datadir that already was at the head: one written without
        // the ancestors does not get them by running the init again.
        for ancestor in &ancestors {
            let stored = provider.block_hash(ancestor.header.number)?;
            if stored != Some(ancestor.hash) {
                return Err(eyre::eyre!(
                    "the datadir stores {stored:?} as the hash of block {}, the ancestor header has {}; it was initialised without the ancestor headers: use a new datadir",
                    ancestor.header.number,
                    ancestor.hash
                ));
            }
        }
    }

    let started = std::time::Instant::now();
    let (accounts, slots) = import_state(
        &provider_factory,
        &state_path,
        state_root,
        cp1::DumpForm::Gov5Head,
        args.chunk,
        |_| Ok(()),
    )?;

    {
        let provider_rw = provider_factory.database_provider_rw()?;
        for stage in StageId::ALL {
            provider_rw.save_stage_checkpoint(stage, StageCheckpoint::new(number))?;
        }
        provider_rw.commit()?;
        provider_factory.static_file_provider().commit()?;
    }
    println!(
        "state: {accounts} accounts, {slots} slots; datadir is at block {number} {hash} ({:.0?})",
        started.elapsed()
    );
    Ok(())
}

#[cfg(test)]
#[path = "init_snapshot_tests.rs"]
mod tests;
