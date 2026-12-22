//! CP1 init end to end on a fixture bundle: the datadir it writes, what the
//! node reads back from it, and the refusals that need a datadir.

use super::*;
use crate::cp1::fixture::{Fixture, genesis_text};
use reth_provider::{HeaderProvider, PruneCheckpointReader};
use reth_storage_api::ChainStateBlockReader;

struct Run {
    fixture: Fixture,
    genesis: PathBuf,
    root: tempfile::TempDir,
}

impl Run {
    fn new(p: u64, k: u64) -> Self {
        let fixture = Fixture::new(p, k);
        let root = tempfile::tempdir().unwrap();
        let genesis = root.path().join("genesis.json");
        std::fs::write(&genesis, genesis_text(1144)).unwrap();
        Self {
            fixture,
            genesis,
            root,
        }
    }

    fn datadir(&self) -> PathBuf {
        self.root.path().join("datadir")
    }

    fn args(&self, extra: &[&str]) -> Args {
        let mut argv = vec![
            "n42-init-snapshot".to_owned(),
            "--chain".to_owned(),
            self.genesis.display().to_string(),
            "--datadir".to_owned(),
            self.datadir().display().to_string(),
            "--bundle".to_owned(),
            self.fixture.dir.path().display().to_string(),
        ];
        argv.extend(extra.iter().map(|s| (*s).to_owned()));
        Args::try_parse_from(argv).unwrap()
    }

    fn init(&self, extra: &[&str], env: &[&str]) -> eyre::Result<Cp1Written> {
        let runner = reth_cli_runner::CliRunner::try_default_runtime()?;
        let env: Vec<String> = env.iter().map(|s| (*s).to_owned()).collect();
        cp1_init(self.args(extra), runner.runtime(), &env)
    }
}

#[test]
fn cp1_init_writes_a_datadir_the_node_starts_from() {
    let run = Run::new(3, 1);
    let fixture = &run.fixture;
    let written = run.init(&[], &["PATH", "HOME"]).unwrap();
    let p = fixture.headers[3].hash();
    assert_eq!(written.anchor.pivot_number, 3);
    assert_eq!(written.anchor.pivot_hash, p);
    assert_eq!(written.anchor.post_state_root, fixture.root());
    assert_eq!(written.anchor.anchor_block_number, 4);
    assert_eq!(written.anchor.q, 4);
    assert_eq!(written.node_dir, run.datadir());
    assert_eq!(
        cp1_anchor::Cp1Anchor::read(&written.node_dir).unwrap(),
        Some(written.anchor.clone())
    );
    // The anchor Commit QC is stored for the start (cross-client rule: a
    // start without journal adopts it and enters its view + 1).
    let anchor_qc = written.anchor.anchor_quorum_certificate().unwrap().unwrap();
    assert_eq!(anchor_qc.view, written.anchor.anchor_qc_view);
    assert_eq!(anchor_qc.block_hash, written.anchor.anchor_block_hash);
    let mut mismatched = written.anchor.clone();
    mismatched.anchor_qc_view += 1;
    assert!(mismatched.anchor_quorum_certificate().is_err());

    // The node's QMDB store opens on the base at P.
    let store = cp1_anchor::open_cp1_qmdb_store(
        &written.anchor,
        1144,
        fixture.chain.genesis_hash,
        &written.node_dir.join(QMDB_CHECKPOINT),
        64,
    )
    .unwrap();
    assert_eq!(store.base_block_hash(), p);
    assert_eq!(store.base_root(), fixture.root());
    assert_eq!(store.root_for(p).unwrap(), Some(fixture.root()));
    drop(store);
    // A record that names another root is refused against the base.
    let mut wrong = written.anchor.clone();
    wrong.post_state_root = B256::repeat_byte(1);
    let message = cp1_anchor::open_cp1_qmdb_store(
        &wrong,
        1144,
        fixture.chain.genesis_hash,
        &written.node_dir.join(QMDB_CHECKPOINT),
        64,
    )
    .unwrap_err()
    .to_string();
    assert!(message.contains("cp1-anchor.json names"), "{message}");
    let message = cp1_anchor::open_cp1_qmdb_store(
        &written.anchor,
        1145,
        fixture.chain.genesis_hash,
        &written.node_dir.join(QMDB_CHECKPOINT),
        64,
    )
    .unwrap_err()
    .to_string();
    assert!(message.contains("this node runs chain 1145"), "{message}");

    // P's executed fields are those header P+1 carries.
    let registry = n42_consensus::executed_fields::ExecutedFieldsRegistry::open(
        &written.node_dir.join("executed_fields.log"),
        fixture.chain.genesis_hash,
    )
    .unwrap();
    assert_eq!(
        registry.get(&p),
        Some(n42_consensus::ExecutedFields::carried_by(
            &fixture.headers[4].header
        ))
    );

    // The native headers of max(P-255, 1)..=P.
    let (store, _) = n42_consensus_service::native_header_store::NativeHeaderStore::open(
        written
            .node_dir
            .join(n42_consensus_service::native_header_store::NATIVE_HEADER_STORE_FILE),
    )
    .unwrap();
    for number in 1..=3 {
        assert!(
            store.contains(&fixture.headers[number].hash()),
            "block {number}"
        );
    }

    // The execution layer: P with its hash, the real headers below it, the
    // state of the dump.
    {
        let runner = reth_cli_runner::CliRunner::try_default_runtime().unwrap();
        let Environment {
            provider_factory, ..
        } = run
            .args(&[])
            .env
            .init::<N42Node>(AccessRights::RO, runner.runtime())
            .unwrap();
        let provider = provider_factory.database_provider_ro().unwrap();
        assert_eq!(provider.last_block_number().unwrap(), 3);
        // No state history below P (devlog-262): reads at P and above take
        // an unchanged key from the state tables.
        for segment in n42_node::cp1_history::CP1_HISTORY_SEGMENTS {
            assert_eq!(
                provider.get_prune_checkpoint(segment).unwrap(),
                Some(reth_prune_types::PruneCheckpoint::pruned_through(3)),
                "{segment}"
            );
        }
        for number in 0..=3u64 {
            assert_eq!(
                provider.block_hash(number).unwrap(),
                Some(fixture.headers[number as usize].hash()),
                "block {number}"
            );
        }
        assert_eq!(
            provider.header_by_number(3).unwrap(),
            Some(fixture.headers[3].header.clone())
        );
        assert_eq!(
            provider.block_number(fixture.headers[2].hash()).unwrap(),
            Some(2)
        );
        // CP1 section 7: a real header below P is served by the header RPC,
        // which reads it as a block (reth's `recovered_block`): an empty
        // body over the real header, by number and by hash. (The Profile-1
        // block hash is the node's to apply; P reads the same way here.)
        for id in [
            alloy_eips::BlockHashOrNumber::Number(2),
            alloy_eips::BlockHashOrNumber::Hash(fixture.headers[2].hash()),
        ] {
            let block = reth_provider::BlockReader::recovered_block(
                &provider,
                id,
                reth_provider::TransactionVariant::NoHash,
            )
            .unwrap()
            .unwrap_or_else(|| panic!("block {id:?} readable"));
            assert_eq!(block.header(), &fixture.headers[2].header);
            assert!(block.body().transactions.is_empty());
        }
        // Those bodies are placeholders (the bundle carries no body): the
        // JSON-RPC gate learns every indexed hash below the first body, P
        // included, and refuses blocks by them (`n42_node::cp1_rpc`).
        let bounds = n42_node::cp1_rpc::SnapshotBounds::at(3, fixture.headers[4].hash());
        let hashes = n42_node::cp1_rpc::SnapshotHashes::default();
        hashes.fill_from(&provider, &bounds).unwrap();
        for number in 1..=3u64 {
            assert_eq!(
                hashes.number(&fixture.headers[number as usize].hash()),
                Some(number)
            );
        }
        assert_eq!(hashes.number(&fixture.headers[4].hash()), None);
        let contract = Address::repeat_byte(0xc1);
        let account = provider
            .tx_ref()
            .get::<tables::HashedAccounts>(keccak256(contract))
            .unwrap()
            .unwrap();
        assert_eq!(account.nonce, 1);
        assert!(account.bytecode_hash.is_some());
        let emptied = Address::repeat_byte(0xe0);
        assert!(
            provider
                .tx_ref()
                .get::<tables::HashedAccounts>(keccak256(emptied))
                .unwrap()
                .is_none()
        );
    }

    // P is reth's stored safe and finalized block, so the node answers both
    // tags from its first boot: the provider the node builds loads them
    // before any forkchoice update.
    {
        let runner = reth_cli_runner::CliRunner::try_default_runtime().unwrap();
        let Environment {
            provider_factory, ..
        } = run
            .args(&[])
            .env
            .init::<N42Node>(AccessRights::RO, runner.runtime())
            .unwrap();
        {
            let provider = provider_factory.database_provider_ro().unwrap();
            assert_eq!(provider.last_safe_block_number().unwrap(), Some(3));
            assert_eq!(provider.last_finalized_block_number().unwrap(), Some(3));
        }
        let blockchain =
            reth_provider::providers::BlockchainProvider::new(provider_factory).unwrap();
        // The stored view that bounds an operator floor is the pivot's, below
        // the bundle's q: a floor CP1 accepts (q + 2) passes, one at the
        // pivot's view does not.
        let vote_log = written.node_dir.join("vote_log.bin");
        let (native_headers, _) = n42_consensus_service::native_header_store::NativeHeaderStore::open(
            written
                .node_dir
                .join(n42_consensus_service::native_header_store::NATIVE_HEADER_STORE_FILE),
        )
        .unwrap();
        let files = stored_view::StoredFiles {
            vote_log_path: &vote_log,
            native_headers: Some(&native_headers),
            block_journal: None,
            snapshot: None,
        };
        let stored_views = || stored_view::stored_views(&blockchain, &files, |_| 0);
        let stored = stored_views().unwrap().block;
        let pivot_view = n42_network::gov5_header_view(&fixture.headers[3].header).unwrap();
        assert_eq!(stored, Some(pivot_view));
        assert!(pivot_view < written.anchor.q);
        let start = |floor| {
            n42_consensus_service::persistence::refuse_floor_below_stored_view(
                &vote_log,
                n42_consensus_service::persistence::JournalState::Missing,
                Some(floor),
                true,
                stored_views,
            )
        };
        start(written.anchor.q + 2).unwrap();
        assert!(start(pivot_view).is_err());
        let in_memory = blockchain.canonical_in_memory_state();
        let pivot = alloy_eips::BlockNumHash::new(3, p);
        assert_eq!(in_memory.get_safe_num_hash(), Some(pivot));
        assert_eq!(in_memory.get_finalized_num_hash(), Some(pivot));
    }

    // A second init into the same directories is refused.
    let message = format!("{:#}", run.init(&[], &[]).unwrap_err());
    assert!(message.contains("already holds"), "{message}");
    // With a fresh node directory, the execution layer still holds blocks.
    let other = run.root.path().join("node");
    let message = format!(
        "{:#}",
        run.init(&["--n42-data-dir", other.to_str().unwrap()], &[])
            .unwrap_err()
    );
    assert!(message.contains("the datadir is at block 3"), "{message}");
}

#[test]
fn cp1_init_refuses_a_forbidden_variable_before_writing() {
    let run = Run::new(3, 1);
    let message = format!(
        "{:#}",
        run.init(&[], &["PATH", "N42_GOV5_STATE_ROOT_TRUST"])
            .unwrap_err()
    );
    assert!(message.contains("N42_GOV5_STATE_ROOT_TRUST"), "{message}");
    assert!(!run.datadir().exists());
}

#[test]
fn cp1_init_refuses_a_bad_bundle_before_writing() {
    let run = Run::new(3, 1);
    std::fs::write(run.fixture.path(cp1::STATE), "{}\n").unwrap();
    let message = format!("{:#}", run.init(&[], &[]).unwrap_err());
    assert!(message.contains("sha256"), "{message}");
    assert!(!run.datadir().exists());
}

#[test]
fn a_profile1_chain_has_no_gov5_init() {
    let fixture_run = Run::new(3, 1);
    let datadir = fixture_run.datadir();
    let argv = [
        "n42-init-snapshot",
        "--chain",
        fixture_run.genesis.to_str().unwrap(),
        "--datadir",
        datadir.to_str().unwrap(),
        "--header",
        "h",
        "--state",
        "s",
        "--expected-hash",
        "0x0000000000000000000000000000000000000000000000000000000000000000",
        "--genesis-range",
        "r",
        "--genesis-hash",
        "0x0000000000000000000000000000000000000000000000000000000000000000",
    ];
    let args = Args::try_parse_from(argv).unwrap();
    let runner = reth_cli_runner::CliRunner::try_default_runtime().unwrap();
    let message = run(args, runner.runtime(), &[]).unwrap_err().to_string();
    assert!(message.contains("only from a CP1 bundle"), "{message}");
    assert!(!fixture_run.datadir().exists());
}

/// The start's seeding read of `written`'s record for a node that runs
/// `chain_id` from the QMDB base at P and holds `canonical` (number, hash).
fn seed_anchor_qc(
    written: &Cp1Written,
    chain_id: u64,
    genesis_hash: B256,
    canonical: &[(u64, B256)],
) -> Result<Option<n42_primitives::consensus::QuorumCertificate>, String> {
    let base = (
        written.anchor.pivot_number,
        written.anchor.pivot_hash,
        written.anchor.post_state_root,
    );
    cp1_anchor::Cp1Anchor::read_bound_anchor_qc(
        &written.node_dir,
        chain_id,
        genesis_hash,
        Some(base),
        |number| {
            canonical
                .iter()
                .find(|(held, _)| *held == number)
                .map(|(_, hash)| *hash)
        },
    )
}

fn held(fixture: &Fixture, up_to: u64) -> Vec<(u64, B256)> {
    (0..=up_to)
        .map(|number| (number, fixture.headers[number as usize].hash()))
        .collect()
}

#[test]
fn the_cp1_anchor_qc_seeds_only_when_bound_to_the_node_snapshot() {
    let run = Run::new(3, 1);
    let fixture = &run.fixture;
    let written = run.init(&[], &["PATH", "HOME"]).unwrap();
    let genesis_hash = fixture.chain.genesis_hash;

    // At P, and past P with the anchor block P+1 in the canonical chain.
    for up_to in [3, 4] {
        let qc = seed_anchor_qc(&written, 1144, genesis_hash, &held(fixture, up_to))
            .unwrap()
            .unwrap();
        assert_eq!(
            (qc.view, qc.block_hash),
            (
                written.anchor.anchor_qc_view,
                written.anchor.anchor_block_hash
            )
        );
    }

    // Another chain or genesis.
    let error = seed_anchor_qc(&written, 1145, genesis_hash, &held(fixture, 3)).unwrap_err();
    assert!(error.contains("this node runs chain 1145"), "{error}");
    let error =
        seed_anchor_qc(&written, 1144, B256::repeat_byte(7), &held(fixture, 3)).unwrap_err();
    assert!(error.contains("this node runs chain 1144"), "{error}");

    // Another QMDB base than the record's pivot.
    let error = cp1_anchor::Cp1Anchor::read_bound_anchor_qc(
        &written.node_dir,
        1144,
        genesis_hash,
        Some((3, written.anchor.pivot_hash, B256::repeat_byte(1))),
        |number| Some(fixture.headers[number as usize].hash()),
    )
    .unwrap_err();
    assert!(error.contains("QMDB execution base"), "{error}");

    // The node's canonical P is another block.
    let mut other_pivot = held(fixture, 2);
    other_pivot.push((3, B256::repeat_byte(3)));
    let error = seed_anchor_qc(&written, 1144, genesis_hash, &other_pivot).unwrap_err();
    assert!(
        error.contains("the node's canonical block there"),
        "{error}"
    );

    // Past P on another branch: its block P+1 is not the anchor block.
    let mut other_branch = held(fixture, 3);
    other_branch.push((4, B256::repeat_byte(4)));
    let error = seed_anchor_qc(&written, 1144, genesis_hash, &other_branch).unwrap_err();
    assert!(
        error.contains("the node's canonical block there"),
        "{error}"
    );
}

#[test]
fn a_validly_signed_anchor_qc_on_an_unlinked_block_is_not_adopted() {
    // A bundle with the same pivot whose anchor QC names block P+2: validly
    // signed by the genesis set, but a node at P (or P+1) does not hold the
    // block, so the QC does not bind to its head.
    let run = Run::new(3, 2);
    let fixture = &run.fixture;
    let written = run.init(&[], &["PATH", "HOME"]).unwrap();
    let genesis_hash = fixture.chain.genesis_hash;
    assert_eq!(written.anchor.anchor_block_number, 5);
    assert!(
        written
            .anchor
            .anchor_quorum_certificate()
            .unwrap()
            .is_some()
    );
    for up_to in [3, 4] {
        let error =
            seed_anchor_qc(&written, 1144, genesis_hash, &held(fixture, up_to)).unwrap_err();
        assert!(
            error.contains("not in the node's canonical chain"),
            "{error}"
        );
    }
    // Once the node holds the anchor block, the QC binds.
    assert!(
        seed_anchor_qc(&written, 1144, genesis_hash, &held(fixture, 5))
            .unwrap()
            .is_some()
    );

    // Another bundle's record (validly signed QC, another pivot and anchor
    // block) in this node's data directory: refused against the node.
    let other = Run::new(5, 1);
    let other_written = other.init(&[], &["PATH", "HOME"]).unwrap();
    std::fs::copy(
        cp1_anchor::Cp1Anchor::path(&other_written.node_dir),
        cp1_anchor::Cp1Anchor::path(&written.node_dir),
    )
    .unwrap();
    let error = seed_anchor_qc(&written, 1144, genesis_hash, &held(fixture, 3)).unwrap_err();
    assert!(error.contains("names pivot 5"), "{error}");
}

#[test]
fn an_oversized_or_corrupt_cp1_anchor_record_gives_no_qc() {
    let run = Run::new(3, 1);
    let fixture = &run.fixture;
    let written = run.init(&[], &["PATH", "HOME"]).unwrap();
    let genesis_hash = fixture.chain.genesis_hash;
    let path = cp1_anchor::Cp1Anchor::path(&written.node_dir);
    let canonical = held(fixture, 3);
    let write_with = |anchor_qc: Option<serde_json::Value>| {
        let mut record = written.anchor.clone();
        record.anchor_qc = anchor_qc;
        record.write(&written.node_dir).unwrap();
    };

    // A corrupt anchor_qc field leaves the record readable (the start's
    // other CP1 checks are unchanged) and gives no QC.
    for (value, reason) in [
        (serde_json::json!("0xzz"), "anchor_qc"),
        (serde_json::json!(5), "not a hex string"),
        (serde_json::json!("0x0102"), "anchor_qc"),
    ] {
        write_with(Some(value));
        assert!(cp1_anchor::Cp1Anchor::read(&written.node_dir).is_ok());
        let error = seed_anchor_qc(&written, 1144, genesis_hash, &canonical).unwrap_err();
        assert!(error.contains(reason), "{error}");
    }

    // A record without the QC (written before the rule).
    write_with(None);
    assert!(matches!(
        seed_anchor_qc(&written, 1144, genesis_hash, &canonical),
        Ok(None)
    ));

    // An oversized record is refused before it is read.
    let mut text = serde_json::to_vec_pretty(&written.anchor).unwrap();
    text.resize(cp1_anchor::CP1_ANCHOR_SEED_MAX_BYTES as usize + 1, b' ');
    std::fs::write(&path, &text).unwrap();
    let error = seed_anchor_qc(&written, 1144, genesis_hash, &canonical).unwrap_err();
    assert!(error.contains("-byte bound"), "{error}");

    // A record that does not parse.
    std::fs::write(&path, b"{not json").unwrap();
    assert!(seed_anchor_qc(&written, 1144, genesis_hash, &canonical).is_err());

    // No record.
    std::fs::remove_file(&path).unwrap();
    assert!(matches!(
        seed_anchor_qc(&written, 1144, genesis_hash, &canonical),
        Ok(None)
    ));
}

/// devlog-239: a node started from CP1 restarts after more than
/// `KEEP` (256) blocks followed the pivot and after the log was compacted;
/// a log that lost the pivot's fields (compacted before the pin) is repaired
/// from header P+1 in the native header store, and refused without it.
///
/// Each start is the node's CP1 bootstrap
/// (`cp1_anchor::install_cp1_executed_fields`) in a fresh process registry;
/// the node's run files its blocks into the process registry as the
/// state-root job does. The process registry is used only by this test in
/// this test binary.
#[test]
fn a_cp1_restart_finds_the_pivot_fields_after_pruning() {
    use n42_consensus::ExecutedFields;
    use n42_consensus::executed_fields::{
        ExecutedFieldsRegistry, KEEP, KEEP_DURABLE, reset_executed_fields_registry_for_tests,
    };
    use n42_consensus_service::native_header_store::{NATIVE_HEADER_STORE_FILE, NativeHeaderStore};

    fn block(tag: u64, n: u64) -> (B256, ExecutedFields) {
        let hash = keccak256([tag.to_be_bytes(), n.to_be_bytes()].concat());
        let fields = ExecutedFields {
            state_root: hash,
            receipts_root: alloy_consensus::EMPTY_ROOT_HASH,
            logs_bloom: Default::default(),
            gas_used: n,
            requests_hash: n42_chainspec::profile1::PROFILE1_REQUESTS_HASH,
        };
        (hash, fields)
    }
    // The node's run after P: `blocks` blocks executed and filed.
    fn run_node(tag: u64, blocks: u64) {
        for n in 1..=blocks {
            let (hash, fields) = block(tag, n);
            n42_consensus::remember_executed_fields(hash, fields).unwrap();
        }
    }
    // A start in a new process.
    let start = |written: &Cp1Written, fixture: &Fixture| {
        reset_executed_fields_registry_for_tests();
        cp1_anchor::install_cp1_executed_fields(
            &written.anchor,
            fixture.chain.genesis_hash,
            &fixture.headers[0].header,
            &written.node_dir.join("executed_fields.log"),
            &written.node_dir.join(NATIVE_HEADER_STORE_FILE),
        )
    };
    let pivot_fields = |fixture: &Fixture| {
        ExecutedFields::carried_by(&fixture.headers[fixture.p as usize + 1].header)
    };
    let records = |log: &Path| {
        (std::fs::metadata(log).unwrap().len() as usize - 40)
            / n42_consensus::executed_fields::RECORD_LEN
    };

    // 300 blocks after P: the incident.
    let run = Run::new(3, 1);
    let written = run.init(&[], &["PATH", "HOME"]).unwrap();
    let (fixture, p, log) = (
        &run.fixture,
        written.anchor.pivot_hash,
        written.node_dir.join("executed_fields.log"),
    );
    start(&written, fixture).expect("the first start");
    run_node(1, 300);
    assert!(records(&log) > KEEP + 1);
    start(&written, fixture).expect("a restart 300 blocks after P");
    assert_eq!(
        n42_consensus::executed_fields(&p),
        Some(pivot_fields(fixture))
    );

    // More than 4096 records: the log is compacted, the pivot kept in
    // memory and on disk.
    let run = Run::new(4, 1);
    let written = run.init(&[], &["PATH", "HOME"]).unwrap();
    let (fixture, p, log) = (
        &run.fixture,
        written.anchor.pivot_hash,
        written.node_dir.join("executed_fields.log"),
    );
    start(&written, fixture).expect("the first start");
    run_node(2, 4 * KEEP_DURABLE as u64 + 100);
    assert!(records(&log) < 4 * KEEP_DURABLE, "compacted");
    assert_eq!(
        n42_consensus::executed_fields(&p),
        Some(pivot_fields(fixture)),
        "in memory"
    );
    start(&written, fixture).expect("a restart after a compaction");
    assert_eq!(
        n42_consensus::executed_fields(&p),
        Some(pivot_fields(fixture))
    );

    // A log a node before the pin compacted: P is gone from the file.
    let run = Run::new(5, 1);
    let written = run.init(&[], &["PATH", "HOME"]).unwrap();
    let (fixture, p, log) = (
        &run.fixture,
        written.anchor.pivot_hash,
        written.node_dir.join("executed_fields.log"),
    );
    {
        let mut unpinned = ExecutedFieldsRegistry::open(&log, fixture.chain.genesis_hash).unwrap();
        for n in 1..=(4 * KEEP_DURABLE as u64 + 100) {
            let (hash, fields) = block(3, n);
            unpinned.insert(hash, fields).unwrap();
        }
    }
    assert_eq!(
        ExecutedFieldsRegistry::open_pinned(&log, fixture.chain.genesis_hash, &[p])
            .unwrap()
            .get(&p),
        None
    );
    // The init stored headers up to P only: no P+1, the start is refused.
    let message = format!("{:#}", start(&written, fixture).unwrap_err());
    assert!(
        message.contains("cannot be recovered") && message.contains("does not hold block P+1"),
        "{message}"
    );
    // Header P+1 as the running node stores it: P's fields are refiled
    // from it, durably and pinned.
    let next = &fixture.headers[fixture.p as usize + 1];
    let (store, _) =
        NativeHeaderStore::open(written.node_dir.join(NATIVE_HEADER_STORE_FILE)).unwrap();
    assert!(store.append(next.header.number, &next.encode()).unwrap());
    drop(store);
    start(&written, fixture).expect("a restart repaired from header P+1");
    assert_eq!(
        n42_consensus::executed_fields(&p),
        Some(pivot_fields(fixture))
    );
    assert_eq!(
        ExecutedFieldsRegistry::open_pinned(&log, fixture.chain.genesis_hash, &[p])
            .unwrap()
            .get(&p),
        Some(pivot_fields(fixture))
    );
    reset_executed_fields_registry_for_tests();
}

/// CP1 next-block amendment on gov5's vector v2: the init verifies
/// `next-block.rlp` with the bundle, stores block P+1 beside the record, and
/// the node's start reads it back bound to the record (hash P+1, parent P).
#[test]
fn cp1_init_stores_the_verified_next_block_of_gov5_vector_v2() {
    let vector = crate::cp1::tests::Gov5Vector::load();
    let datadir = vector.dir.path().join("datadir");
    let args = Args::try_parse_from([
        "n42-init-snapshot".to_owned(),
        "--chain".to_owned(),
        vector.genesis_path().display().to_string(),
        "--datadir".to_owned(),
        datadir.display().to_string(),
        "--bundle".to_owned(),
        vector.bundle().display().to_string(),
    ])
    .unwrap();
    let runner = reth_cli_runner::CliRunner::try_default_runtime().unwrap();
    let written = cp1_init(args, runner.runtime(), &[]).unwrap();
    assert_eq!(written.anchor.pivot_hash, vector.hash("header_p_hash"));
    assert_eq!(
        written.anchor.next_block_hash,
        Some(vector.hash("block_hash"))
    );

    let path = cp1_anchor::next_block_path(&written.node_dir);
    let stored = std::fs::read(&path).unwrap();
    let want = vector.json["next_block_file_hex"].as_str().unwrap();
    assert_eq!(stored, alloy_primitives::hex::decode(want).unwrap());
    let block = written
        .anchor
        .read_next_block(&written.node_dir)
        .unwrap()
        .expect("stored");
    assert_eq!(block.block_hash, vector.hash("block_hash"));
    assert_eq!(block.transactions.len(), 3);

    // A record that names another P+1 does not take the stored block.
    let mut other = written.anchor.clone();
    other.next_block_hash = Some(B256::repeat_byte(9));
    let message = other.read_next_block(&written.node_dir).unwrap_err();
    assert!(message.contains("names block 5"), "{message}");
    // Nor a record without one.
    other.next_block_hash = None;
    assert!(other.read_next_block(&written.node_dir).is_err());
}

/// A bundle without `next-block.rlp` stores none: the node starts as today.
#[test]
fn cp1_init_without_next_block_stores_none() {
    let run = Run::new(3, 1);
    let written = run.init(&[], &[]).unwrap();
    assert!(!cp1_anchor::next_block_path(&written.node_dir).exists());
    assert!(
        written
            .anchor
            .read_next_block(&written.node_dir)
            .unwrap()
            .is_none()
    );
}

/// A datadir the native snapshot init (`gov5_init`) wrote before it recorded
/// the history boundary: reth's dummy chain below the head N, N, and blocks
/// the node appended after it. The start backfill finds N and writes the
/// boundary once.
#[test]
fn a_native_snapshot_datadir_gets_its_history_boundary_at_start() {
    use n42_node::cp1_history::{backfill_history_boundary, native_snapshot_head};
    let run = Run::new(3, 1);
    let runner = reth_cli_runner::CliRunner::try_default_runtime().unwrap();
    let Environment {
        provider_factory, ..
    } = run
        .args(&[])
        .env
        .init::<N42Node>(AccessRights::RW, runner.runtime())
        .unwrap();
    let insert = |header: alloy_consensus::Header| {
        let provider_rw = provider_factory.database_provider_rw().unwrap();
        let number = header.number;
        let block = reth_primitives_traits::SealedBlock::<n42_tx_types::Block>::from_sealed_parts(
            SealedHeader::seal_slow(header),
            Default::default(),
        )
        .try_recover()
        .unwrap();
        provider_rw.insert_block(&block).unwrap();
        provider_rw
            .static_file_provider()
            .latest_writer(StaticFileSegment::Receipts)
            .unwrap()
            .increment_block(number)
            .unwrap();
        provider_factory.static_file_provider().commit().unwrap();
        provider_rw.commit().unwrap();
        block.hash()
    };
    {
        // Only block zero: nothing to detect.
        let provider = provider_factory.database_provider_ro().unwrap();
        assert_eq!(native_snapshot_head(&provider).unwrap(), None);
    }
    let head = alloy_consensus::Header {
        number: 6,
        parent_hash: B256::repeat_byte(9),
        ..Default::default()
    };
    let head_hash = head.hash_slow();
    {
        let provider_rw = provider_factory.database_provider_rw().unwrap();
        setup_without_evm(&provider_rw, SealedHeader::seal_slow(head), |n| {
            alloy_consensus::Header {
                number: n,
                ..Default::default()
            }
        })
        .unwrap();
        provider_factory.static_file_provider().commit().unwrap();
        provider_rw.commit().unwrap();
    }
    for number in 7..=9 {
        let parent_hash = provider_factory
            .database_provider_ro()
            .unwrap()
            .block_hash(number - 1)
            .unwrap()
            .unwrap();
        insert(alloy_consensus::Header {
            number,
            parent_hash,
            ..Default::default()
        });
    }

    let provider_rw = provider_factory.database_provider_rw().unwrap();
    assert_eq!(provider_rw.block_hash(5).unwrap(), Some(B256::ZERO));
    assert_eq!(provider_rw.block_hash(6).unwrap(), Some(head_hash));
    assert_eq!(native_snapshot_head(&provider_rw).unwrap(), Some(6));
    // A Profile-1 chain without a CP1 record is left alone.
    assert_eq!(
        backfill_history_boundary(&provider_rw, None, false).unwrap(),
        None
    );
    assert_eq!(
        backfill_history_boundary(&provider_rw, None, true).unwrap(),
        Some(6)
    );
    assert_eq!(
        backfill_history_boundary(&provider_rw, None, true).unwrap(),
        None
    );
    for segment in n42_node::cp1_history::CP1_HISTORY_SEGMENTS {
        assert_eq!(
            provider_rw.get_prune_checkpoint(segment).unwrap(),
            Some(reth_prune_types::PruneCheckpoint::pruned_through(6)),
            "{segment}"
        );
    }
}

/// A Profile-1 start from a bundle goes on only with its bound anchor QC; a
/// start without a bundle has none and needs none.
#[test]
fn a_bundle_start_needs_its_bound_anchor_qc() {
    use n42_primitives::consensus::QuorumCertificate;
    let qc = QuorumCertificate::genesis();
    assert_eq!(cp1_anchor::require_anchor_qc(Ok(None), false), Ok(None));
    assert_eq!(
        cp1_anchor::require_anchor_qc(Ok(Some(qc.clone())), true),
        Ok(Some(qc))
    );
    for (read, reason) in [
        (Ok(None), "carries none"),
        (Err("not P+1".to_owned()), "not P+1"),
    ] {
        let error = cp1_anchor::require_anchor_qc(read, true).unwrap_err();
        assert!(error.contains("CP1 anchor QC not adopted"), "{error}");
        assert!(error.contains(reason), "{error}");
        assert!(error.contains("a vote floor above every view"), "{error}");
    }
}

/// devlog-294: a bundle whose anchor is above P+1 stores headers above its
/// pivot. Their views stay at or below q, so every floor CP1 accepts (q + 2)
/// is above them.
#[test]
fn a_bundle_floor_is_above_every_header_the_init_stores() {
    let run = Run::new(3, 3);
    let written = run.init(&[], &["PATH", "HOME"]).unwrap();
    let (native_headers, _) = n42_consensus_service::native_header_store::NativeHeaderStore::open(
        written
            .node_dir
            .join(n42_consensus_service::native_header_store::NATIVE_HEADER_STORE_FILE),
    )
    .unwrap();
    assert!(native_headers.max_number() > Some(written.anchor.pivot_number + 1));
    let runner = reth_cli_runner::CliRunner::try_default_runtime().unwrap();
    let Environment {
        provider_factory, ..
    } = run
        .args(&[])
        .env
        .init::<N42Node>(AccessRights::RO, runner.runtime())
        .unwrap();
    let blockchain = reth_provider::providers::BlockchainProvider::new(provider_factory).unwrap();
    let files = stored_view::StoredFiles {
        vote_log_path: &written.node_dir.join("vote_log.bin"),
        native_headers: Some(&native_headers),
        block_journal: None,
        snapshot: None,
    };
    let stored = stored_view::stored_views(&blockchain, &files, |_| 0)
        .unwrap()
        .block;
    let pivot = &run.fixture.headers[3].header;
    assert!(stored > Some(n42_network::gov5_header_view(pivot).unwrap()));
    assert!(stored <= Some(written.anchor.q));
}
