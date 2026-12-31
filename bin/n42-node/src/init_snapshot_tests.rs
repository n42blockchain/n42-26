//! CP1 init end to end on a fixture bundle: the datadir it writes, what the
//! node reads back from it, and the refusals that need a datadir.

use super::*;
use crate::cp1::fixture::{self, Fixture, Shape};
use reth_cli_commands::init_state::without_evm::setup_without_evm;
use reth_provider::StateProviderFactory;
use reth_provider::{HeaderProvider, PruneCheckpointReader};
use reth_storage_api::{AccountReader, ChainStateBlockReader, StateProvider};
use std::collections::BTreeMap;

/// The default maximum reserves 8 TB of addresses for every open database; the
/// tests of a machine with many CPUs open more of them at once than fit.
const DB_MAX_SIZE: &str = "--db.max-size=16GB";

fn small_db() -> reth_db::mdbx::DatabaseArguments {
    reth_db::mdbx::DatabaseArguments::default().with_geometry_max_size(Some(16 << 30))
}

struct Run {
    fixture: Fixture,
    genesis: PathBuf,
    root: tempfile::TempDir,
}

impl Run {
    fn new(p: u64, k: u64) -> Self {
        Self::with_shape(p, k, Shape::default())
    }

    fn with_shape(p: u64, k: u64, shape: Shape) -> Self {
        let fixture = Fixture::with_shape(p, k, shape);
        let root = tempfile::tempdir().unwrap();
        let genesis = root.path().join("genesis.json");
        std::fs::write(&genesis, fixture::genesis_text_in(shape)).unwrap();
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
            DB_MAX_SIZE.to_owned(),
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
    let (store, _) = cp1_anchor::open_cp1_qmdb_store(
        &written.anchor,
        1144,
        fixture.chain.genesis_hash,
        &written.node_dir.join(QMDB_CHECKPOINT),
        None,
        &|_, _| Ok(()),
    )
    .unwrap();
    assert_eq!(
        store.max_replay_depth(),
        n42_node::qmdb_state_root::DEFAULT_QMDB_REPLAY_DEPTH
    );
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
        None,
        &|_, _| Ok(()),
    )
    .unwrap_err()
    .to_string();
    assert!(message.contains("cp1-anchor.json names"), "{message}");
    let message = cp1_anchor::open_cp1_qmdb_store(
        &written.anchor,
        1145,
        fixture.chain.genesis_hash,
        &written.node_dir.join(QMDB_CHECKPOINT),
        None,
        &|_, _| Ok(()),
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
    for header in &fixture.headers[1..=3] {
        assert!(
            store.contains(&header.hash()),
            "block {}",
            header.header.number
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
        let (native_headers, _) =
            n42_consensus_service::native_header_store::NativeHeaderStore::open(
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
            n42_consensus_service::persistence::check_stored_views(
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
    // With a fresh node directory, the datadir still holds the stores.
    let other = run.root.path().join("node");
    let message = format!(
        "{:#}",
        run.init(&["--n42-data-dir", other.to_str().unwrap()], &[])
            .unwrap_err()
    );
    assert!(message.contains("the datadir already holds"), "{message}");
    // Neither refusal marks a directory that is in use.
    cp1_import::refuse_unfinished_import(&[&run.datadir(), &other]).unwrap();
}

/// Runs the whole init on `bundle` with a new datadir; also whether that
/// datadir exists afterwards.
fn init_bundle(genesis: &Path, bundle: &Path) -> (eyre::Result<Cp1Written>, bool) {
    let root = tempfile::tempdir().unwrap();
    let datadir = root.path().join("datadir");
    let args = Args::try_parse_from([
        "n42-init-snapshot",
        DB_MAX_SIZE,
        "--chain",
        genesis.to_str().unwrap(),
        "--datadir",
        datadir.to_str().unwrap(),
        "--bundle",
        bundle.to_str().unwrap(),
    ])
    .unwrap();
    let runner = reth_cli_runner::CliRunner::try_default_runtime().unwrap();
    let outcome = cp1_init(args, runner.runtime(), &[]);
    (outcome, datadir.exists())
}

/// A manifest field that differs from the files refuses the bundle before the
/// datadir exists; the line names the field and both values.
#[test]
fn a_manifest_field_that_differs_from_the_files_is_refused_by_name() {
    let run = Run::new(3, 1);
    let fixture = &run.fixture;
    let live = |storage: Option<&BTreeMap<B256, B256>>| storage.map_or(0, BTreeMap::len) as u64;
    let accounts = fixture.state.accounts.len() as u64;
    let slots: u64 = fixture
        .state
        .accounts
        .values()
        .map(|account| live(account.storage.as_ref()))
        .sum();
    let other = B256::repeat_byte(9);
    type Edit = Box<dyn Fn(&mut cp1::Manifest)>;
    let counter = |name: &'static str, files: u64| -> (&str, String, String, Edit) {
        let given = files + 1;
        (
            name,
            given.to_string(),
            files.to_string(),
            Box::new(move |m| {
                m.extra.insert(name.to_owned(), serde_json::json!(given));
            }),
        )
    };
    let cases: [(&str, String, String, Edit); 9] = [
        counter("accounts", accounts),
        counter("storage_slots", slots),
        counter("qmdb_live_leaves", accounts + slots),
        (
            "post_state_root",
            other.to_string(),
            fixture.root().to_string(),
            Box::new(move |m| m.post_state_root = other),
        ),
        (
            "deferred_depth",
            "2".into(),
            "1".into(),
            Box::new(|m| m.deferred_depth = 2),
        ),
        (
            "anchor_qc_view",
            "5".into(),
            "4".into(),
            Box::new(|m| m.anchor_qc_view = 5),
        ),
        (
            "anchor_block_number",
            "5".into(),
            "4".into(),
            Box::new(|m| m.anchor_block_number = 5),
        ),
        (
            "anchor_block_hash",
            other.to_string(),
            fixture.headers[4].hash().to_string(),
            Box::new(move |m| m.anchor_block_hash = other),
        ),
        (
            "anchor_lowest_header",
            "2".into(),
            "1".into(),
            Box::new(|m| m.anchor_lowest_header = 2),
        ),
    ];
    let mut wrong = Vec::new();
    for (field, given, found, edit) in cases {
        fixture.write_manifest(edit);
        let (outcome, datadir_exists) = init_bundle(&run.genesis, fixture.dir.path());
        let outcome = outcome.map(|_| "taken").map_err(|e| format!("{e:#}"));
        let line = format!("({field}: the manifest says {given}, the files give {found})");
        if datadir_exists || !matches!(&outcome, Err(e) if e.contains(&line)) {
            wrong.push(format!("{field}: datadir {datadir_exists}, {outcome:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The shared vectors in the directory `N42_IMPORT_FIELDS`, which are not in
/// the repository: each has the outcome it names, a refusal comes before the
/// datadir exists, and one for a field names that field and both values.
#[test]
#[ignore = "needs the vectors' directory"]
fn import_fields_vectors_have_the_named_outcome() {
    given_vectors_have_the_named_outcome(
        "N42_IMPORT_FIELDS",
        "52cb3f0630b3ca2a683fb6314bf55b50742d0c83acf5451ae54a1fb9e40e8bb1",
        18,
    );
}

/// As above, the set `import-bundle-2-1` in `N42_IMPORT_BUNDLE_2`.
#[test]
#[ignore = "needs the vectors' directory"]
fn import_bundle_2_vectors_have_the_named_outcome() {
    given_vectors_have_the_named_outcome(
        "N42_IMPORT_BUNDLE_2",
        "2068aff4a107abd7727471a9fdde0e02e8f8cef76915f6f3fd77170b5b62bc19",
        52,
    );
}

fn given_vectors_have_the_named_outcome(var: &str, sha256: &str, count: usize) {
    let dir = PathBuf::from(std::env::var_os(var).unwrap());
    assert_eq!(cp1::sha256_file(&dir.join("vectors.json")).unwrap(), sha256);
    let index: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("vectors.json")).unwrap()).unwrap();
    let text = |value: &serde_json::Value| {
        value
            .as_str()
            .map_or_else(|| value.to_string(), ToOwned::to_owned)
    };
    let mut wrong = Vec::new();
    let cases = index["cases"].as_array().unwrap();
    assert_eq!(cases.len(), count);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        // A case may have a genesis of its own.
        let genesis = case["genesis"]["file"].as_str();
        let genesis = genesis
            .or(index["genesis"]["file"].as_str())
            .unwrap_or("genesis.json");
        for file in case["files"].as_array().unwrap() {
            let sha256 = cp1::sha256_file(&dir.join(file["file"].as_str().unwrap())).unwrap();
            assert_eq!(file["sha256"], format!("0x{sha256}"), "{name}");
        }
        let (outcome, datadir_exists) = init_bundle(&dir.join(genesis), &dir.join(name));
        let outcome = outcome.map(|_| "taken").map_err(|e| format!("{e:#}"));
        println!("{name}: {outcome:?}");
        let right = match (case["expected"].as_str().unwrap(), &outcome) {
            ("accept", outcome) => outcome.is_ok(),
            ("refuse", Err(error)) => {
                // The field is named, and both values unless the given one is
                // missing or of another form.
                let named = case.get("field").is_none_or(|field| {
                    let field = text(field);
                    let both = format!(
                        "({field}: the manifest says {}, the files give {})",
                        text(&case["given_value"]),
                        text(&case["true_value"])
                    );
                    [
                        both,
                        format!("the manifest has no {field}, "),
                        format!("the manifest's {field} is "),
                    ]
                    .iter()
                    .any(|line| error.contains(line))
                });
                !datadir_exists && named
            }
            _ => false,
        };
        if !right {
            wrong.push(format!("{name}: datadir {datadir_exists}, {outcome:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Every case of the shared vectors `import-append-position-1`, a complete
/// bundle each: taken, or refused for the reason the case names and before
/// the datadir exists.
#[test]
fn append_position_vectors_have_the_named_outcome() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/import-append-position-1");
    let index: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("vectors.json")).unwrap()).unwrap();
    let cases = index["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 11);
    let genesis = std::fs::read_to_string(dir.join("genesis.json")).unwrap();
    let (spec, _, _) = n42_chainspec::profile1::profile1_chain_spec_from_text(&genesis).unwrap();
    let chain = cp1::Cp1Chain::from_genesis(&spec.genesis).unwrap();
    let mut wrong = Vec::new();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let expected: Option<&[&str]> = match (
            case["expected"].as_str().unwrap(),
            case["rule"].as_u64().unwrap(),
        ) {
            ("accept", _) => None,
            ("refuse", 1) => Some(&["has a zero leaf hash"]),
            ("refuse", 2) => Some(&["qmdb_next_slot", "slot log is not contiguous"]),
            other => panic!("{name}: {other:?}"),
        };
        let (outcome, datadir_exists) = init_bundle(&dir.join("genesis.json"), &dir.join(name));
        match (&outcome, expected) {
            (Ok(_), None) => {
                let verified = cp1::verify_bundle(&dir.join(name), &chain).unwrap();
                assert_eq!(
                    verified.tree.next_slot(),
                    case["true_next_slot"].as_u64().unwrap(),
                    "{name}"
                );
            }
            (Err(error), Some(needles))
                if needles
                    .iter()
                    .any(|needle| format!("{error:#}").contains(needle)) =>
            {
                assert!(!datadir_exists, "{name}: refused after the datadir");
            }
            _ => wrong.push(format!("{name}: {:?}", outcome.map(|_| "taken"))),
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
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

/// The init writes nothing into a directory another process holds, and holds
/// it itself only until it returns.
#[test]
fn cp1_init_needs_the_consensus_directory_to_itself() {
    let run = Run::new(3, 1);
    let dir = run.root.path().join("consensus");
    let path = dir.display().to_string();
    let held = n42_consensus_service::dir_lock::take(&dir).unwrap();
    let message = format!(
        "{:#}",
        run.init(&["--n42-data-dir", &path], &[]).unwrap_err()
    );
    assert!(message.contains("another running process"), "{message}");
    let names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, [n42_consensus_service::dir_lock::LOCK_FILE]);
    drop(held);
}

/// The init refuses a node directory that holds any file a node writes there, before it
/// writes anything. The files come from the writers themselves, so one that is added
/// later is asked for here.
#[test]
fn cp1_init_refuses_every_file_of_a_node() {
    use n42_consensus::VoteLogWriter;
    use n42_consensus_service::{block_journal, halt, native_header_store, persistence as p};
    let used = tempfile::tempdir().unwrap();
    let at = |name: &str| used.path().join(name);
    let vote_log = at("vote_log.bin");
    p::record_started(&vote_log).unwrap();
    p::begin_vote_floor_request(&vote_log, p::JournalState::Missing, Some(5)).unwrap();
    p::store_vote_record_loss(&vote_log, p::VoteRecordLoss::Abstaining(3)).unwrap();
    let log = p::FileVoteLog::open(vote_log).unwrap();
    let mut qc = n42_primitives::consensus::QuorumCertificate::genesis();
    qc.view = 3;
    log.record_timeout_count(3, 1).unwrap();
    log.record_lock(&qc).unwrap();
    log.end_wait(3, &qc).unwrap();
    std::fs::write(at(p::RETIRED_FILE), b"").unwrap();
    log.record_committed_head(&qc).unwrap();
    log.record_view_entry(&n42_consensus::EntryCertificate::Qc(qc))
        .unwrap();
    log.record_restore_corruption(3, "test").unwrap();
    halt::Halt::open(used.path())
        .unwrap()
        .trip(halt::HaltEvidence {
            reason: halt::HaltReason::ConflictingCommit {
                number: 1,
                committed: B256::ZERO,
                conflicting: B256::ZERO,
            },
            view: 3,
            commit_qc: None,
            at_unix_ms: 0,
        });
    block_journal::BlockJournal::open(at(block_journal::BLOCK_JOURNAL_FILE)).unwrap();
    let headers = at(native_header_store::NATIVE_HEADER_STORE_FILE);
    native_header_store::NativeHeaderStore::open(headers).unwrap();
    let written = std::fs::read_dir(used.path()).unwrap();
    let mut names: Vec<String> = written
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(names.len() >= 11, "{names:?}");
    // Written in the course of a run only, or left by a stop.
    names.extend(
        [
            "consensus_state.json",
            "consensus_state.json.execution-lineage",
            "executed_fields.log",
            "equivocations.jsonl",
            n42_consensus_service::committed_head_resolver::DIVERGENCE_FLAG_FILE,
            n42_consensus_service::committed_head_resolver::FORK_EVIDENCE_FILE,
            n42_consensus_service::waiting_commits::WAITING_COMMITS_FILE,
            "waiting_commits.bin.unread.2",
            "vote_log.tmp",
            "locked_qc.bin.tmp",
            "fork-evidence.json.tmp",
            QMDB_CHECKPOINT,
            "gov5_qmdb_branches.bin.base.qmdb",
            "gov5_qmdb_branches.wal",
            cp1_anchor::CP1_ANCHOR_FILE,
            cp1_anchor::CP1_NEXT_BLOCK_FILE,
        ]
        .map(str::to_owned),
    );
    let run = Run::new(3, 1);
    for name in &names {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(name), b"").unwrap();
        let refused = refuse_used_node_dir(dir.path());
        assert!(refused.is_err(), "{name}");
        let node_dir = dir.path().display().to_string();
        let message = format!(
            "{:#}",
            run.init(&["--n42-data-dir", &node_dir], &[]).unwrap_err()
        );
        let expected = format!("already holds {name}");
        assert!(message.contains(&expected), "{message}");
        assert!(!run.datadir().exists(), "{name}: something was written");
    }
    // The default: beside the execution layer.
    std::fs::create_dir(run.datadir()).unwrap();
    std::fs::write(run.datadir().join("locked_qc.bin"), b"").unwrap();
    let message = format!("{:#}", run.init(&[], &[]).unwrap_err());
    assert!(message.contains("already holds locked_qc.bin"), "{message}");
    assert_eq!(std::fs::read_dir(run.datadir()).unwrap().count(), 1);

    // Not a directory: nothing is known about it.
    let file = used.path().join("vote_log.bin");
    assert!(refuse_used_node_dir(&file).is_err());
    // The lock file of a process says nothing.
    let dir = tempfile::tempdir().unwrap();
    drop(n42_consensus_service::dir_lock::take(dir.path()).unwrap());
    refuse_used_node_dir(dir.path()).unwrap();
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

/// As a source of the committed head the anchor needs the chain, the genesis and
/// its QC only: a node whose canonical block at its height is another one still
/// offers it. A record that cannot be read is not an absent one.
#[test]
fn the_anchor_names_its_commit_whatever_block_is_canonical_there() {
    let run = Run::new(3, 1);
    let written = run.init(&[], &["PATH", "HOME"]).unwrap();
    let genesis_hash = run.fixture.chain.genesis_hash;
    let read = |chain_id, held: Option<B256>| {
        cp1_anchor::Cp1Anchor::read_committed_anchor(
            &written.node_dir,
            chain_id,
            genesis_hash,
            |_| held,
        )
    };
    for held in [None, Some(B256::repeat_byte(4))] {
        let record = read(1144, held).unwrap();
        assert_eq!(record.height, Some(4));
        assert_eq!(record.view, Some(written.anchor.anchor_qc_view));
        let qc = record.qc.unwrap();
        assert_eq!(qc.block_hash, written.anchor.anchor_block_hash);
    }
    let error = read(1145, None).unwrap().qc.unwrap_err();
    assert!(error.contains("this node runs chain 1145"), "{error}");
    // A QC that does not decode leaves its view and height known.
    let mut record = written.anchor.clone();
    record.anchor_qc = Some(serde_json::json!("0x0102"));
    record.write(&written.node_dir).unwrap();
    let got = read(1144, None).unwrap();
    assert_eq!(got.view, Some(written.anchor.anchor_qc_view));
    assert!(got.qc.is_err());
    let path = cp1_anchor::Cp1Anchor::path(&written.node_dir);
    std::fs::write(&path, b"{").unwrap();
    let got = read(1144, None).unwrap();
    assert!(got.qc.is_err() && got.view.is_none());
    std::fs::remove_file(&path).unwrap();
    assert_eq!(read(1144, None), None);
}

/// Fixed bytes of a record as the init writes it now: it must be read, and its
/// QC must verify under the fixture's genesis set. A red test here is a changed
/// format: nodes started from the old record would wait.
#[test]
fn the_stored_anchor_record_is_still_read_and_verified() {
    use n42_consensus::protocol::quorum::{ConsensusSigningProfile, verify_commit_qc_with_profile};
    let fixture = Fixture::new(3, 1);
    let dir = tempfile::tempdir().unwrap();
    let text = include_str!("../testdata/cp1_anchor_record_v1.json");
    std::fs::write(cp1_anchor::Cp1Anchor::path(dir.path()), text).unwrap();
    let genesis_hash = fixture.chain.genesis_hash;
    let record =
        cp1_anchor::Cp1Anchor::read_committed_anchor(dir.path(), 1144, genesis_hash, |_| None)
            .unwrap();
    assert_eq!(record.height, Some(4));
    let qc = record.qc.unwrap();
    let profile = ConsensusSigningProfile::H2V4(fixture.chain.identity());
    verify_commit_qc_with_profile(&qc, &fixture.chain.validators, &B256::ZERO, profile).unwrap();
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
            n42_consensus::note_applied_head(hash);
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
    run_node(2, 4 * KEEP_DURABLE as u64 + 200);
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
        for n in 1..=(4 * KEEP_DURABLE as u64 + 200) {
            let (hash, fields) = block(3, n);
            unpinned.insert(hash, fields).unwrap();
            unpinned.note_applied_head(hash);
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
        DB_MAX_SIZE.to_owned(),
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

    // The first start of a chain from this import: the block after the pivot must be named,
    // and it and the QC that names it must be here.
    let anchor = &written.anchor;
    let head = (anchor.anchor_block_number, anchor.anchor_block_hash);
    assert_eq!(head.0, anchor.pivot_number + 1);
    let floor = |head| {
        cp1_anchor::Cp1Anchor::first_start_floor(
            &written.node_dir,
            anchor.chain_id,
            anchor.genesis_hash,
            head,
        )
    };
    assert_eq!(floor(head), Ok(anchor.q + 2));
    let pivot = floor((anchor.pivot_number, anchor.pivot_hash)).unwrap_err();
    assert!(
        pivot.contains(&format!("must name {}:{},", head.0, head.1))
            && pivot.contains("the block before it"),
        "{pivot}"
    );
    assert!(floor((head.0, B256::repeat_byte(9))).is_err());
    assert!(floor((head.0 - 1, head.1)).is_err());
    assert!(floor((head.0, anchor.pivot_hash)).is_err());
    let record = std::fs::read(cp1_anchor::Cp1Anchor::path(&written.node_dir)).unwrap();
    let mut later = anchor.clone();
    later.anchor_block_number += 1;
    later.write(&written.node_dir).unwrap();
    assert!(floor((head.0 + 1, head.1)).is_err());
    std::fs::write(cp1_anchor::Cp1Anchor::path(&written.node_dir), record).unwrap();
    assert!(floor(head).is_ok());
    std::fs::remove_file(&path).unwrap();
    assert!(floor(head).unwrap_err().contains("no body"));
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

/// The committed head is offered the anchor at every start, also one that cannot
/// be read; the engine adopts it only while its lock is genesis and it binds.
#[test]
fn the_anchor_is_a_committed_head_source_beside_any_lock() {
    use cp1_anchor::{StartAnchor, start_anchor};
    use n42_consensus_service::committed_head_resolver::AnchorRecord;
    let qc = n42_primitives::consensus::QuorumCertificate::genesis();
    let bound = || Ok(Some(qc.clone()));
    let read = Some(AnchorRecord::from(qc.clone()));
    let unread = AnchorRecord {
        height: None,
        view: None,
        qc: Err("not JSON".to_owned()),
    };
    assert_eq!(
        start_anchor(bound(), read.clone(), true, true),
        Ok(StartAnchor {
            adopt: Some(qc.clone()),
            committed: read.clone(),
        })
    );
    for unbound in [bound(), Ok(None), Err("not P+1".to_owned())] {
        if unbound != bound() {
            start_anchor(unbound.clone(), read.clone(), true, true).unwrap_err();
        }
        for committed in [read.clone(), None, Some(unread.clone())] {
            assert_eq!(
                start_anchor(unbound.clone(), committed.clone(), false, true),
                Ok(StartAnchor {
                    adopt: None,
                    committed,
                })
            );
        }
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

/// A datadir under test for the start check of a voting node.
type Factory = reth_provider::ProviderFactory<
    reth_node_builder::NodeTypesWithDBAdapter<N42Node, reth_db::DatabaseEnv>,
>;

fn open(args: Args) -> (Factory, PathBuf) {
    let runner = reth_cli_runner::CliRunner::try_default_runtime().unwrap();
    let Environment {
        provider_factory,
        data_dir,
        ..
    } = args
        .env
        .init::<N42Node>(AccessRights::RW, runner.runtime())
        .unwrap();
    (provider_factory, data_dir.static_files())
}

/// Appends empty blocks with their real hashes up to `to`, as the node does:
/// static files first, then the transaction that moves the head.
fn grow(factory: &Factory, to: u64) {
    let provider_rw = factory.database_provider_rw().unwrap();
    let from = provider_rw.last_block_number().unwrap() + 1;
    let mut parent_hash = provider_rw.block_hash(from - 1).unwrap().unwrap();
    for number in from..=to {
        let block = reth_primitives_traits::SealedBlock::<n42_tx_types::Block>::from_sealed_parts(
            SealedHeader::seal_slow(alloy_consensus::Header {
                number,
                parent_hash,
                ..Default::default()
            }),
            Default::default(),
        )
        .try_recover()
        .unwrap();
        parent_hash = block.hash();
        provider_rw.insert_block(&block).unwrap();
        provider_rw
            .static_file_provider()
            .latest_writer(StaticFileSegment::Receipts)
            .unwrap()
            .increment_block(number)
            .unwrap();
    }
    factory.static_file_provider().commit().unwrap();
    provider_rw.commit().unwrap();
    set_head(factory, to);
}

fn set_head(factory: &Factory, head: u64) {
    let provider_rw = factory.database_provider_rw().unwrap();
    provider_rw
        .save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(head))
        .unwrap();
    provider_rw.commit().unwrap();
}

fn start_check((factory, files): &(Factory, PathBuf)) -> eyre::Result<Option<u64>> {
    use n42_node::header_window::{check_datadir, check_opened_datadir};
    let early = check_datadir(factory.db_ref(), files);
    // The check after the open says the same when it has to look itself.
    let late = check_opened_datadir(&factory.database_provider_ro().unwrap(), None);
    assert_eq!(
        early.as_ref().err().map(ToString::to_string),
        late.err().map(|error| error.to_string())
    );
    early
}

/// The check as `main` runs it: on closed files, before the node opens them.
fn check_closed(datadir: &str) -> eyre::Result<Option<u64>> {
    let datadir = Path::new(datadir);
    n42_node::header_window::check_datadir_at(
        &datadir.join("db"),
        small_db(),
        &datadir.join("static_files"),
    )
}

#[test]
fn the_start_check_passes_every_normal_datadir() {
    // No datadir at all.
    let run = Run::new(3, 1);
    assert_eq!(
        check_closed(run.datadir().to_str().unwrap()).unwrap(),
        Some(0)
    );
    assert!(!run.datadir().exists());
    // Genesis only, then a short chain, then one longer than the window.
    let datadir = open(run.args(&[]));
    assert_eq!(start_check(&datadir).unwrap(), Some(0));
    for head in [1, 5, 256, 257, 300] {
        grow(&datadir.0, head);
        assert_eq!(start_check(&datadir).unwrap(), Some(head));
    }
}

#[test]
fn the_start_check_passes_a_bundle_import() {
    for p in [3, 300] {
        let run = Run::new(p, 1);
        run.init(&[], &[]).unwrap();
        let datadir = open(run.args(&[]));
        assert_eq!(start_check(&datadir).unwrap(), Some(p));
        grow(&datadir.0, p + 10);
        assert_eq!(start_check(&datadir).unwrap(), Some(p + 10));
    }
}

/// The datadir of a head import from before the ancestor headers: only the
/// head has its hash.
fn old_import(number: u64) -> (Run, (Factory, PathBuf)) {
    let run = Run::new(3, 1);
    let datadir = open(run.args(&[]));
    let head = alloy_consensus::Header {
        number,
        parent_hash: B256::repeat_byte(9),
        ..Default::default()
    };
    let provider_rw = datadir.0.database_provider_rw().unwrap();
    setup_without_evm(&provider_rw, SealedHeader::seal_slow(head), |n| {
        alloy_consensus::Header {
            number: n,
            ..Default::default()
        }
    })
    .unwrap();
    datadir.0.static_file_provider().commit().unwrap();
    provider_rw.commit().unwrap();
    (run, datadir)
}

#[test]
fn a_voting_node_refuses_an_old_head_import_until_the_window_is_past_it() {
    let (_run, datadir) = old_import(300);
    let error = start_check(&datadir).unwrap_err().to_string();
    for part in [
        "refusing to start a node that may vote",
        "holds 1 of the 256 block hashes 45..=300 that BLOCKHASH in block 301",
        "block 45 is missing",
        "--ancestor-headers",
        "until its head is at block 555 or above",
    ] {
        assert!(error.contains(part), "{part}: {error}");
    }
    grow(&datadir.0, 554);
    let error = start_check(&datadir).unwrap_err().to_string();
    assert!(error.contains("holds 255 of the 256"), "{error}");
    assert!(error.contains("block 299 is missing"), "{error}");
    grow(&datadir.0, 555);
    assert_eq!(start_check(&datadir).unwrap(), Some(555));
    // An unwind below that point is caught by the second look.
    let provider = datadir.0.database_provider_ro().unwrap();
    n42_node::header_window::check_opened_datadir(&provider, Some(555)).unwrap();
    drop(provider);
    set_head(&datadir.0, 500);
    let provider = datadir.0.database_provider_ro().unwrap();
    assert!(n42_node::header_window::check_opened_datadir(&provider, Some(555)).is_err());
}

/// What a crash can leave behind never refuses a normal datadir.
#[test]
fn the_start_check_after_a_crash() {
    use n42_node::header_window::check_datadir;
    let run = Run::new(3, 1);
    let datadir = open(run.args(&[]));
    grow(&datadir.0, 300);
    // Static files synced, the transaction lost: the database names the head.
    set_head(&datadir.0, 290);
    assert_eq!(start_check(&datadir).unwrap(), Some(290));
    // A database ahead of the static files: reth unwinds to where they end.
    set_head(&datadir.0, 310);
    assert_eq!(
        check_datadir(datadir.0.db_ref(), &datadir.1).unwrap(),
        Some(300)
    );
    // Files cut off by a crash: left to the check after the repair.
    set_head(&datadir.0, 300);
    let offsets = std::fs::read_dir(&datadir.1)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            name.contains("headers") && name.ends_with(".off")
        })
        .expect("the offsets of the header file");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(offsets)
        .unwrap();
    let length = file.metadata().unwrap().len();
    file.set_len(length - 64).unwrap();
    assert_eq!(check_datadir(datadir.0.db_ref(), &datadir.1).unwrap(), None);
}

/// A first start that died after it made the database file and before it made the
/// tables: nothing is refused, reth makes the tables at the next start.
#[test]
fn the_start_check_leaves_a_database_without_tables_to_reth() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    drop(reth_db::create_db(&db, small_db()).unwrap());
    assert!(db.join("mdbx.dat").exists());
    let checked = n42_node::header_window::check_datadir_at(
        &db,
        small_db(),
        &dir.path().join("static_files"),
    );
    assert_eq!(checked.unwrap(), None);
}

/// A gov5 chain of `number` empty blocks with what the head import reads.
struct Gov5Chain {
    root: tempfile::TempDir,
    genesis_hash: B256,
    /// Blocks 1..=N.
    headers: Vec<Gov5NativeHeader>,
}

impl Gov5Chain {
    fn new(number: u64) -> Self {
        Self::with_state(
            number,
            serde_json::json!({ "0x4200000000000000000000000000000000000042": { "balance": "0x64" } }),
            "{\"address\":\"0x4200000000000000000000000000000000000042\",\"balance\":\"0x65\"}\n",
        )
    }

    /// As [`Self::new`], with the genesis allocation and the head's dump rows.
    fn with_state(number: u64, alloc: serde_json::Value, rows: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let genesis_text = serde_json::json!({
            "config": {
                "chainId": 1143, "homesteadBlock": 0, "eip150Block": 0, "eip155Block": 0,
                "eip158Block": 0, "byzantiumBlock": 0, "constantinopleBlock": 0,
                "petersburgBlock": 0, "istanbulBlock": 0, "berlinBlock": 0, "londonBlock": 0
            },
            "gasLimit": "0x1c9c380",
            "difficulty": "0x0",
            "alloc": alloc
        })
        .to_string();
        std::fs::write(root.path().join("genesis.json"), &genesis_text).unwrap();
        let genesis: alloy_genesis::Genesis = serde_json::from_str(&genesis_text).unwrap();
        let block_zero = alloy_consensus::Header {
            state_root: B256::from(gov5_qmdb_genesis_tree(&genesis).unwrap().root()),
            gas_limit: 30_000_000,
            ..Default::default()
        };
        let genesis_hash = block_zero.hash_slow();
        std::fs::write(
            root.path().join("genesis.range"),
            Self::range(&block_zero, genesis_hash),
        )
        .unwrap();
        let mut headers: Vec<Gov5NativeHeader> = Vec::new();
        for n in 1..=number {
            headers.push(Gov5NativeHeader {
                header: alloy_consensus::Header {
                    number: n,
                    parent_hash: headers.last().map_or(genesis_hash, Gov5NativeHeader::hash),
                    state_root: B256::repeat_byte(5),
                    base_fee_per_gas: Some(0),
                    blob_gas_used: Some(0),
                    excess_blob_gas: Some(0),
                    timestamp: n,
                    ..Default::default()
                },
                // gov5's own shape, which only its codec hashes right.
                mobile_registry_root: Some(B256::repeat_byte(6)),
            });
        }
        let state = format!("{{\"root\":\"{}\"}}\n{rows}", B256::repeat_byte(5));
        std::fs::write(root.path().join("state.jsonl"), state).unwrap();
        std::fs::write(
            root.path().join("head"),
            hex::encode(headers.last().unwrap().encode()),
        )
        .unwrap();
        Self {
            root,
            genesis_hash,
            headers,
        }
    }

    /// The authenticated range of block zero (`N42FRNG`).
    fn range(header: &alloy_consensus::Header, hash: B256) -> Vec<u8> {
        let raw = alloy_rlp::encode(header);
        let mut block = Vec::new();
        alloy_rlp::Header {
            list: true,
            payload_length: raw.len() + 1,
        }
        .encode(&mut block);
        block.extend_from_slice(&raw);
        block.push(0xc0);
        let mut bytes = b"N42FRNG\x01".to_vec();
        bytes.extend_from_slice(&1143_u64.to_le_bytes());
        bytes.extend_from_slice(hash.as_slice());
        for value in [0_u64, 0, 1, 0] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        for value in [
            hash,
            header.parent_hash,
            header.state_root,
            header.receipts_root,
            header.transactions_root,
        ] {
            bytes.extend_from_slice(value.as_slice());
        }
        for blob in [&raw[..], &block[..], &[][..]] {
            bytes.extend_from_slice(&(blob.len() as u32).to_le_bytes());
            bytes.extend_from_slice(blob);
        }
        let digest = blake3::hash(&bytes);
        bytes.extend_from_slice(digest.as_bytes());
        bytes
    }

    fn head(&self) -> u64 {
        self.headers.len() as u64
    }

    fn path(&self, name: &str) -> String {
        self.root.path().join(name).display().to_string()
    }

    fn write_ancestors(&self, headers: impl IntoIterator<Item = Gov5NativeHeader>) -> String {
        let text: String = headers
            .into_iter()
            .map(|header| format!("0x{}\n", hex::encode(header.encode())))
            .collect();
        std::fs::write(self.path("ancestors"), text).unwrap();
        self.path("ancestors")
    }

    fn args(&self, extra: &[&str]) -> Args {
        let (genesis_hash, head_hash) = (
            self.genesis_hash.to_string(),
            self.headers.last().unwrap().hash().to_string(),
        );
        let mut argv = vec!["n42-init-snapshot".to_owned(), DB_MAX_SIZE.to_owned()];
        for (name, value) in [
            ("--chain", self.path("genesis.json")),
            ("--datadir", self.path("datadir")),
            ("--header", self.path("head")),
            ("--state", self.path("state.jsonl")),
            ("--expected-hash", head_hash),
            ("--genesis-range", self.path("genesis.range")),
            ("--genesis-hash", genesis_hash),
        ] {
            argv.extend([name.to_owned(), value]);
        }
        argv.extend(extra.iter().map(|s| (*s).to_owned()));
        Args::try_parse_from(argv).unwrap()
    }

    fn init(&self, extra: &[&str]) -> eyre::Result<()> {
        let runner = reth_cli_runner::CliRunner::try_default_runtime()?;
        run(self.args(extra), runner.runtime(), &[])
    }

    /// The datadir the import wrote, opened as a node opens it: on the chain
    /// spec bound to gov5's block zero.
    fn open(&self) -> (Factory, PathBuf) {
        self.open_with(&[])
    }

    fn open_with(&self, extra: &[&str]) -> (Factory, PathBuf) {
        let mut args = self.args(extra);
        let file = File::open(self.path("genesis.range")).unwrap();
        let range = decode_finalized_range_stream(file, 1143, self.genesis_hash).unwrap();
        Arc::make_mut(&mut args.env.chain).genesis_header =
            SealedHeader::new(range.entries()[0].header().clone(), self.genesis_hash);
        open(args)
    }
}

#[test]
fn a_head_import_without_its_ancestors_is_refused_before_the_datadir_exists() {
    let chain = Gov5Chain::new(300);
    let window = || chain.headers[44..299].to_vec();
    let refused = |extra: &[&str], parts: &[&str]| {
        let error = chain.init(extra).unwrap_err().to_string();
        for part in parts {
            assert!(error.contains(part), "{part}: {error}");
        }
        assert!(!chain.root.path().join("datadir").exists(), "{error}");
    };
    refused(
        &[],
        &[
            "no --ancestor-headers file is given",
            "0 of the 255 headers 45..=299 below head 300",
            "block 45 is missing",
            "--allow-missing-ancestor-headers",
        ],
    );
    // One missing in the middle, one at the bottom.
    for missing in [120, 45] {
        let file = chain.write_ancestors(
            window()
                .into_iter()
                .filter(|header| header.header.number != missing),
        );
        refused(
            &["--ancestor-headers", &file],
            &[
                "254 of the 255 headers 45..=299",
                &format!("block {missing} is missing"),
            ],
        );
    }
    // A header of another branch in the place of block 200.
    let mut other = window();
    other[155].header.gas_used = 1;
    let file = chain.write_ancestors(other);
    refused(
        &["--ancestor-headers", &file],
        &[
            "broken link: block 201 names the parent",
            "99 of the 255 headers 45..=299 link up to head 300",
        ],
    );
    // Lines that are no canonical header.
    let good = hex::encode(chain.headers[298].encode());
    for (line, part) in [
        ("zz".to_owned(), "line 2: not a hex string"),
        (
            good[..good.len() - 2].to_owned(),
            "line 2: does not decode as a gov5 header",
        ),
    ] {
        std::fs::write(chain.path("ancestors"), format!("{good}\n{line}\n")).unwrap();
        refused(&["--ancestor-headers", &chain.path("ancestors")], &[part]);
    }
}

#[test]
fn a_head_import_with_its_ancestors_knows_every_hash() {
    let chain = Gov5Chain::new(300);
    // Any order, and more than needed.
    let file = chain.write_ancestors(chain.headers.iter().rev().cloned());
    chain.init(&["--ancestor-headers", &file]).unwrap();
    // Again on the same datadir: nothing to do, nothing wrong.
    chain.init(&["--ancestor-headers", &file]).unwrap();
    assert_eq!(check_closed(&chain.path("datadir")).unwrap(), Some(300));
    let datadir = chain.open();
    {
        let provider = datadir.0.database_provider_ro().unwrap();
        for header in &chain.headers[44..] {
            let number = header.header.number;
            assert_eq!(provider.block_hash(number).unwrap(), Some(header.hash()));
            assert_eq!(provider.block_number(header.hash()).unwrap(), Some(number));
            assert_eq!(
                provider.header_by_number(number).unwrap().as_ref(),
                Some(&header.header)
            );
            // Only the head reads as a block.
            use reth_provider::BlockBodyIndicesProvider;
            assert_eq!(
                provider.block_body_indices(number).unwrap().is_some(),
                number == chain.head()
            );
        }
        assert_eq!(provider.block_hash(44).unwrap(), Some(B256::ZERO));
        assert_eq!(provider.best_block_number().unwrap(), 300);
        for segment in n42_node::cp1_history::CP1_HISTORY_SEGMENTS {
            assert_eq!(
                provider.get_prune_checkpoint(segment).unwrap(),
                Some(reth_prune_types::PruneCheckpoint::pruned_through(300)),
            );
        }
        // The boundary for older datadirs finds block 45 and lowers nothing.
        let provider_rw = datadir.0.database_provider_rw().unwrap();
        assert_eq!(
            n42_node::cp1_history::backfill_history_boundary(&provider_rw, None, true).unwrap(),
            None
        );
    }
    assert_eq!(start_check(&datadir).unwrap(), Some(300));
    grow(&datadir.0, 301);
    assert_eq!(start_check(&datadir).unwrap(), Some(301));
}

/// Past the first static file nothing is written between block zero and the
/// block below the ancestors; the rest reads as before, the files grow over
/// their ends, and the datadir opens again.
#[test]
fn a_head_import_starts_its_files_at_the_ancestors() {
    let chain = Gov5Chain::new(600);
    let config = chain.path("reth.toml");
    let per_file: String = [
        "headers",
        "transactions",
        "receipts",
        "transaction_senders",
        "account_change_sets",
        "storage_change_sets",
    ]
    .map(|segment| format!("{segment} = 100\n"))
    .concat();
    std::fs::write(
        &config,
        format!("[static_files.blocks_per_file]\n{per_file}"),
    )
    .unwrap();
    let file = chain.write_ancestors(chain.headers.iter().cloned());
    // The second time on the same datadir: nothing to do, nothing wrong.
    for _ in 0..2 {
        chain
            .init(&["--ancestor-headers", &file, "--config", &config])
            .unwrap();
    }
    let datadir = chain.open_with(&["--config", &config]);
    let files = datadir.0.static_file_provider();
    for segment in StaticFileSegment::iter() {
        let first = files.find_fixed_range(segment, 344);
        assert!(files.directory().join(segment.filename(&first)).exists());
        for block in [100, 200] {
            let skipped = reth_static_file_types::SegmentRangeInclusive::new(block, block + 99);
            let path = files.directory().join(segment.filename(&skipped));
            assert!(!path.exists(), "{path:?}");
        }
    }
    {
        let provider = datadir.0.database_provider_ro().unwrap();
        assert_eq!(provider.block_hash(0).unwrap(), Some(chain.genesis_hash));
        assert_eq!(provider.block_hash(344).unwrap(), Some(B256::ZERO));
        for below in [1, 99, 100, 250, 343] {
            assert_eq!(provider.block_hash(below).unwrap(), None, "{below}");
            assert_eq!(provider.header_by_number(below).unwrap(), None);
        }
        for header in &chain.headers[344..] {
            let number = header.header.number;
            assert_eq!(provider.block_hash(number).unwrap(), Some(header.hash()));
            assert_eq!(
                provider.header_by_number(number).unwrap().as_ref(),
                Some(&header.header)
            );
        }
    }
    assert_eq!(start_check(&datadir).unwrap(), Some(600));
    // On in the head's file, then into the next one.
    for to in [650, 720] {
        grow(&datadir.0, to);
        assert_eq!(start_check(&datadir).unwrap(), Some(to));
    }
}

/// Below block 256 the window ends at block 1; block 1 needs no ancestor.
#[test]
fn a_head_import_on_a_short_chain() {
    let chain = Gov5Chain::new(5);
    let error = chain.init(&[]).unwrap_err().to_string();
    assert!(error.contains("0 of the 4 headers 1..=4"), "{error}");
    let file = chain.write_ancestors(chain.headers[..4].iter().cloned());
    chain.init(&["--ancestor-headers", &file]).unwrap();
    assert_eq!(start_check(&chain.open()).unwrap(), Some(5));

    let chain = Gov5Chain::new(1);
    chain.init(&[]).unwrap();
    assert_eq!(start_check(&chain.open()).unwrap(), Some(1));
}

#[test]
fn a_head_import_with_the_switch_is_no_datadir_for_a_voting_node() {
    let chain = Gov5Chain::new(300);
    chain.init(&["--allow-missing-ancestor-headers"]).unwrap();
    {
        let datadir = chain.open();
        let provider = datadir.0.database_provider_ro().unwrap();
        assert_eq!(provider.block_hash(299).unwrap(), Some(B256::ZERO));
        assert_eq!(
            provider.block_hash(300).unwrap(),
            Some(chain.headers[299].hash())
        );
        drop(provider);
        let error = start_check(&datadir).unwrap_err().to_string();
        assert!(error.contains("holds 1 of the 256"), "{error}");
    }
    let error = check_closed(&chain.path("datadir"))
        .unwrap_err()
        .to_string();
    assert!(error.contains("block 45 is missing"), "{error}");
    // The ancestors do not get in afterwards.
    let file = chain.write_ancestors(chain.headers.iter().cloned());
    let error = chain
        .init(&["--ancestor-headers", &file])
        .unwrap_err()
        .to_string();
    assert!(error.contains("use a new datadir"), "{error}");
    // The switch and the file exclude each other.
    let help = Args::try_parse_from([
        "n42-init-snapshot",
        "--ancestor-headers",
        "f",
        "--allow-missing-ancestor-headers",
    ])
    .unwrap_err();
    assert_eq!(help.kind(), clap::error::ErrorKind::ArgumentConflict);
}

type Rows<K> = Vec<(K, B256, U256)>;

fn storage_rows<T>(tx: &impl DbTx) -> Rows<T::Key>
where
    T: reth_db_api::table::DupSort<Value = StorageEntry>,
{
    let mut cursor = tx.cursor_dup_read::<T>().unwrap();
    std::iter::from_fn(|| cursor.next().unwrap())
        .map(|(key, entry)| (key, entry.key, entry.value))
        .collect()
}

/// What an opened datadir answers and holds that is not `accounts`: the reads
/// of the latest state, then the state tables row by row.
fn state_differences(
    factory: &Factory,
    accounts: &BTreeMap<Address, GenesisAccount>,
    storage_v2: bool,
) -> Vec<String> {
    let mut wrong = Vec::new();
    let latest = factory.latest().unwrap();
    for address in accounts.keys().chain([&fixture::ALLOC_GONE]) {
        let expected = accounts.get(address);
        let read = latest.basic_account(address).unwrap();
        if read.map(|read| (read.nonce, read.balance))
            != expected.map(|account| (account.nonce.unwrap_or_default(), account.balance))
        {
            wrong.push(format!("read account {address}: {read:?}"));
        }
        for slot in 0..=9 {
            let slot = B256::with_last_byte(slot);
            let expected = expected
                .and_then(|account| account.storage.as_ref()?.get(&slot).copied())
                .unwrap_or_default();
            let read = latest.storage(*address, slot).unwrap().unwrap_or_default();
            if read != U256::from_be_bytes(expected.0) {
                wrong.push(format!(
                    "read {address} slot {slot}: {read}, not {expected}"
                ));
            }
        }
    }

    let provider = factory.database_provider_ro().unwrap();
    let tx = provider.tx_ref();
    let mut plain: Rows<Address> = Vec::new();
    for (address, account) in accounts {
        for (slot, value) in account.storage.iter().flatten() {
            if !value.is_zero() {
                plain.push((*address, *slot, U256::from_be_bytes(value.0)));
            }
        }
    }
    let mut hashed: Rows<B256> = plain
        .iter()
        .map(|(address, slot, value)| (keccak256(address), keccak256(slot), *value))
        .collect();
    hashed.sort();
    let stored = storage_rows::<tables::HashedStorages>(tx);
    if stored != hashed {
        wrong.push(format!(
            "HashedStorages: {} rows, not {}",
            stored.len(),
            hashed.len()
        ));
    }
    if storage_v2 {
        plain.clear();
    }
    let stored = storage_rows::<tables::PlainStorageState>(tx);
    if stored != plain {
        wrong.push(format!(
            "PlainStorageState: {} rows, not {}",
            stored.len(),
            plain.len()
        ));
    }
    let plain_accounts = if storage_v2 { 0 } else { accounts.len() };
    for (table, rows, expected) in [
        (
            "HashedAccounts",
            tx.entries::<tables::HashedAccounts>().unwrap(),
            accounts.len(),
        ),
        (
            "PlainAccountState",
            tx.entries::<tables::PlainAccountState>().unwrap(),
            plain_accounts,
        ),
        (
            "AccountsTrie",
            tx.entries::<tables::AccountsTrie>().unwrap(),
            0,
        ),
        (
            "StoragesTrie",
            tx.entries::<tables::StoragesTrie>().unwrap(),
            0,
        ),
    ] {
        if rows != expected {
            wrong.push(format!("{table}: {rows} rows, not {expected}"));
        }
    }
    wrong
}

const ALLOC_CHANGES: Shape = Shape {
    chain_id: 4401,
    next_slot: 0,
    zero_leaf: false,
    alloc_changes: true,
    codes: false,
};

/// The tables hold exactly the rows of the dump, whatever the genesis
/// allocates: from a bundle and from a gov5 head, in both layouts.
#[test]
fn the_state_tables_hold_exactly_the_rows_of_the_dump() {
    let mut wrong = Vec::new();
    for storage_v2 in [true, false] {
        let layout = format!("--storage.v2={storage_v2}");
        let run = Run::with_shape(3, 1, ALLOC_CHANGES);
        run.init(&[&layout], &[]).unwrap();
        let (factory, _) = open(run.args(&[]));
        let found = state_differences(&factory, &run.fixture.state.accounts, storage_v2);
        wrong.extend(found.iter().map(|line| format!("bundle {layout}: {line}")));
        drop(factory);

        let kept = fixture::alloc_kept_at_p();
        let mut row = serde_json::to_value(&kept).unwrap();
        row["address"] = serde_json::json!(fixture::ALLOC_KEPT);
        // Enough accounts and slots for rows in both trie tables.
        let mut alloc = fixture::alloc_json();
        for n in 1..=300_u64 {
            let account = Address::from_word(B256::from(U256::from(0x10_0000 + n)));
            alloc[account.to_string()] = serde_json::json!({ "balance": "0x1" });
            let slot = B256::from(U256::from(n)).to_string();
            alloc[fixture::ALLOC_GONE.to_string()]["storage"][&slot] = serde_json::json!(slot);
        }
        let chain = Gov5Chain::with_state(1, alloc, &format!("{row}\n"));
        let accounts = BTreeMap::from([(fixture::ALLOC_KEPT, kept)]);
        chain.init(&[&layout]).unwrap();
        // The init may run again on a datadir at the head.
        for round in ["first", "again"] {
            let (factory, _) = chain.open();
            let found = state_differences(&factory, &accounts, storage_v2);
            wrong.extend(
                found
                    .iter()
                    .map(|line| format!("gov5 head {layout} {round}: {line}")),
            );
            drop(factory);
            if round == "first" {
                chain.init(&[&layout]).unwrap();
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The history the genesis init wrote for block 0 stays. A read at P, once P
/// is below the head, answers the dump; a read below P is refused.
#[test]
fn the_genesis_history_is_not_read_at_or_above_the_pivot() {
    for storage_v2 in [true, false] {
        let layout = format!("--storage.v2={storage_v2}");
        let run = Run::with_shape(3, 1, ALLOC_CHANGES);
        run.init(&[&layout], &[]).unwrap();
        let (factory, _) = open(run.args(&[]));
        grow(&factory, 5);
        let chain = reth_provider::providers::BlockchainProvider::new(factory).unwrap();
        for block in [3, 4] {
            let state = chain.history_by_block_number(block).unwrap();
            for (slot, value) in [(1, 7), (2, 7), (3, 7), (4, 0), (5, 6)] {
                assert_eq!(
                    state
                        .storage(fixture::ALLOC_KEPT, B256::with_last_byte(slot))
                        .unwrap()
                        .unwrap_or_default(),
                    U256::from(value),
                    "{layout} block {block} slot {slot}"
                );
            }
            let kept = state.basic_account(&fixture::ALLOC_KEPT).unwrap().unwrap();
            assert_eq!(kept.balance, U256::from(11), "{layout} block {block}");
            assert!(
                state.basic_account(&fixture::ALLOC_GONE).unwrap().is_none(),
                "{layout} block {block}"
            );
        }
        for block in [0, 2] {
            assert!(
                chain
                    .history_by_block_number(block)
                    .and_then(|state| state.basic_account(&fixture::ALLOC_KEPT))
                    .is_err(),
                "{layout} block {block}"
            );
        }
    }
}

/// Rows that are not the dump's refuse the init: a second value for a slot, a
/// slot too many, an account too many.
#[test]
fn state_tables_that_differ_from_the_dump_are_refused() {
    let shape = Shape {
        alloc_changes: false,
        ..ALLOC_CHANGES
    };
    for storage_v2 in [true, false] {
        let run = Run::with_shape(3, 1, shape);
        run.init(&[&format!("--storage.v2={storage_v2}")], &[])
            .unwrap();
        let (factory, _) = open(run.args(&[]));
        let accounts = run.fixture.state.accounts.len() as u64;
        let slots = {
            let provider = factory.database_provider_ro().unwrap();
            storage_rows::<tables::HashedStorages>(provider.tx_ref()).len() as u64
        };
        let check = |accounts, slots| {
            check_state_tables(&factory, accounts, slots, storage_v2).map_err(|e| e.to_string())
        };
        check(accounts, slots).unwrap();
        let error = check(accounts + 1, slots).unwrap_err();
        assert!(error.contains("HashedAccounts holds"), "{error}");
        let error = check(accounts, slots + 1).unwrap_err();
        assert!(error.contains("HashedStorages holds"), "{error}");

        let provider = factory.database_provider_rw().unwrap();
        provider
            .tx_ref()
            .put::<tables::HashedStorages>(
                keccak256(Address::repeat_byte(0xc1)),
                StorageEntry {
                    key: keccak256(B256::with_last_byte(1)),
                    value: U256::from(8),
                },
            )
            .unwrap();
        provider.commit().unwrap();
        let error = check(accounts, slots + 1).unwrap_err();
        assert!(error.contains("two values for slot"), "{error}");
    }
}

/// An empty account whose row the dump has is an account after the import, in
/// both layouts, with storage or without. The three empty counts are the rows
/// of empty accounts, those of them with storage, and the empty leaves
/// without a row.
#[test]
fn empty_accounts_with_their_rows_are_imported_and_counted() {
    let (plain, with_storage) = (Address::repeat_byte(0xe0), Address::repeat_byte(0xe1));
    let fixture = Fixture::with_extra_empties(3, 1, &[(with_storage, vec![(5, 6)])]);
    let mut state = fixture.state.clone();
    state.accounts.insert(plain, GenesisAccount::default());
    let storage = BTreeMap::from([(B256::with_last_byte(5), B256::with_last_byte(6))]);
    state.accounts.insert(
        with_storage,
        GenesisAccount::default().with_storage(Some(storage)),
    );
    fixture.write_dump(&state);
    let root = tempfile::tempdir().unwrap();
    let genesis = root.path().join("genesis.json");
    std::fs::write(&genesis, fixture::genesis_text(1144)).unwrap();

    let counts = |given: [u64; 3], complete: bool| {
        fixture.write_manifest(|m| {
            let names = [
                "empty_accounts",
                "empty_accounts_with_storage",
                "retained_empty",
            ];
            for (name, value) in names.into_iter().zip(given) {
                m.extra.insert(name.to_owned(), serde_json::json!(value));
            }
            m.extra.insert(
                "empty_counts_complete".to_owned(),
                serde_json::json!(complete),
            );
        });
    };
    let mut wrong = Vec::new();
    for (given, line) in [
        (
            [1, 1, 0],
            "empty_accounts: the manifest says 1, the files give 2",
        ),
        (
            [2, 2, 0],
            "empty_accounts_with_storage: the manifest says 2, the files give 1",
        ),
        (
            [2, 1, 2],
            "retained_empty: the manifest says 2, the files give 0",
        ),
    ] {
        counts(given, true);
        let (outcome, datadir_exists) = init_bundle(&genesis, fixture.dir.path());
        let outcome = outcome.map(|_| "taken").map_err(|e| format!("{e:#}"));
        if datadir_exists || !matches!(&outcome, Err(e) if e.contains(&format!("({line})"))) {
            wrong.push(format!("{given:?}: datadir {datadir_exists}, {outcome:?}"));
        }
        // Without the flag the three are not counts of the exporter.
        counts(given, false);
        if let Err(error) = fixture.verify() {
            wrong.push(format!("{given:?} without the flag: {error:#}"));
        }
    }

    counts([2, 1, 0], true);
    for storage_v2 in [true, false] {
        let layout = format!("--storage.v2={storage_v2}");
        let datadir = root.path().join(format!("datadir-{storage_v2}"));
        let args = || {
            Args::try_parse_from([
                "n42-init-snapshot",
                DB_MAX_SIZE,
                &layout,
                "--chain",
                genesis.to_str().unwrap(),
                "--datadir",
                datadir.to_str().unwrap(),
                "--bundle",
                fixture.dir.path().to_str().unwrap(),
            ])
            .unwrap()
        };
        let runner = reth_cli_runner::CliRunner::try_default_runtime().unwrap();
        match cp1_init(args(), runner.runtime(), &[]) {
            Ok(_) => {
                let (factory, _) = open(args());
                wrong.extend(state_differences(&factory, &state.accounts, storage_v2));
                let latest = factory.latest().unwrap();
                for address in [plain, with_storage] {
                    if latest.basic_account(&address).unwrap().is_none() {
                        wrong.push(format!("{layout}: {address} is no account"));
                    }
                }
            }
            Err(error) => wrong.push(format!("{layout}: {error:#}")),
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// What an import of `fixture`'s bundle says, and whether it left a datadir.
fn refusal_of(genesis: &Path, fixture: &Fixture) -> (Result<(), String>, bool) {
    let (outcome, datadir_exists) = init_bundle(genesis, fixture.dir.path());
    (
        outcome.map(drop).map_err(|error| format!("{error:#}")),
        datadir_exists,
    )
}

/// Format 2 needs every field and every file by name and in its form; each
/// refusal comes before the datadir exists. The whole bundle is imported.
#[test]
fn a_format_2_bundle_needs_every_field_and_file() {
    use cp1::FieldForm;
    use serde_json::{Value, json};

    let run = Run::new(3, 1);
    let fixture = &run.fixture;
    let mut wrong = Vec::new();
    let mut refused = |what: &str, needle: &str| {
        let (outcome, datadir_exists) = refusal_of(&run.genesis, fixture);
        if datadir_exists || !matches!(&outcome, Err(e) if e.contains(needle)) {
            wrong.push(format!("{what}: datadir {datadir_exists}, {outcome:?}"));
        }
    };
    let path = fixture.path(cp1::MANIFEST);
    fixture.write_format_2(|_| {});
    let whole: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let write = |value: &Value| std::fs::write(&path, value.to_string()).unwrap();

    let digits = "5a".repeat(32);
    let forms = cp1::FORMAT_2_FIELDS
        .into_iter()
        .chain([("files_sha256", FieldForm::Files)]);
    for (name, form) in forms.filter(|(name, _)| *name != "format") {
        let mut edited = whole.clone();
        edited.as_object_mut().unwrap().remove(name);
        write(&edited);
        refused(name, &format!("the manifest has no {name}, which"));
        let others = match form {
            FieldForm::Text => vec![json!(7)],
            FieldForm::Integer => vec![json!("7"), json!(-1), json!(7.5)],
            FieldForm::Hash => vec![
                json!(digits),
                json!(format!("0x{}", &digits[2..])),
                json!(format!("0x{digits}5a")),
                json!(format!("0x{}zz", &digits[2..])),
                json!(7),
            ],
            FieldForm::Flag => vec![json!("true"), json!(1)],
            FieldForm::Files => vec![json!([])],
        };
        for value in others.into_iter().chain([Value::Null]) {
            let mut edited = whole.clone();
            edited[name] = value.clone();
            write(&edited);
            refused(
                &format!("{name}: {value}"),
                &match form {
                    FieldForm::Files => format!("{name}: invalid type: "),
                    _ => format!("the manifest's {name} is {value}, not "),
                },
            );
        }
    }
    let mut edited = whole.clone();
    edited["empty_counts_complete"] = json!(false);
    write(&edited);
    refused(
        "incomplete counts",
        "empty_counts_complete: the manifest says false",
    );

    // The values that are compared, one after the other.
    for (name, form) in cp1::FORMAT_2_FIELDS {
        let value = match (name, form) {
            // Not compared: the two texts and the exporter's statement on P+1.
            ("format" | "root_label" | "anchor_domain" | cp1::NEXT_STATE_ROOT, _) => continue,
            (_, FieldForm::Integer) => json!(whole[name].as_u64().unwrap() + 1),
            (_, FieldForm::Hash) => json!(format!("0x{digits}")),
            _ => continue,
        };
        let mut edited = whole.clone();
        edited[name] = value.clone();
        write(&edited);
        let given = value.as_str().map_or(value.to_string(), str::to_owned);
        let needle = if name == "qmdb_next_slot" {
            name.to_owned()
        } else {
            format!("{name}: the manifest says {given}, the files give ")
        };
        refused(&format!("{name} = {given}"), &needle);
    }

    for name in cp1::FORMAT_2_FILES {
        let mut edited = whole.clone();
        edited["files_sha256"].as_object_mut().unwrap().remove(name);
        write(&edited);
        refused(
            name,
            &format!("the manifest lists no sha256 for {name}, which"),
        );
        let mut edited = whole.clone();
        edited["files_sha256"][name] = json!(format!("0x{digits}"));
        write(&edited);
        refused(name, &format!("the manifest's sha256 for {name} is "));
        write(&whole);
        let bytes = std::fs::read(fixture.path(name)).unwrap();
        std::fs::remove_file(fixture.path(name)).unwrap();
        refused(name, name);
        std::fs::write(fixture.path(name), bytes).unwrap();
    }
    let mut edited = whole.clone();
    edited["files_sha256"]["ninth"] = json!(digits);
    write(&edited);
    refused(
        "a ninth file",
        "the manifest lists \"ninth\", which is no file of",
    );

    // A name twice, in the object and among the files.
    let text = whole.to_string();
    std::fs::write(&path, text.replacen('{', "{\"chain_id\":1144,", 1)).unwrap();
    refused("chain_id twice", "chain_id stands twice");
    let files = "\"files_sha256\":{";
    assert!(text.contains(files));
    let twice = format!("{files}\"codes.bin\":\"{digits}\",");
    std::fs::write(&path, text.replacen(files, &twice, 1)).unwrap();
    refused("codes.bin twice", "codes.bin stands twice");

    let mut edited = whole.clone();
    edited["format"] = json!("n42-cp1-bundle/3");
    write(&edited);
    refused("format 3", "a Profile-1 node reads only");
    assert!(wrong.is_empty(), "{wrong:#?}");

    // A field without a meaning is ignored.
    let mut edited = whole;
    edited["note"] = json!("more");
    write(&edited);
    run.init(&[], &[]).unwrap();
}

/// Format 2 begins at block 2, has its Commit QC on P+1, and carries block P
/// with its body as it carries P+1.
#[test]
fn a_format_2_bundle_has_its_anchor_on_the_next_block() {
    for (p, k, needle) in [
        (1, 1, Some("the pivot is block 1; ")),
        (3, 2, Some("the Commit QC names block 5; ")),
        (2, 1, None),
        (300, 1, None),
    ] {
        let run = Run::new(p, k);
        run.fixture.verify().unwrap();
        run.fixture.write_format_2(|_| {});
        let (outcome, datadir_exists) = refusal_of(&run.genesis, &run.fixture);
        match needle {
            None => outcome.unwrap(),
            Some(needle) => {
                let error = outcome.unwrap_err();
                assert!(error.contains(needle) && !datadir_exists, "{error}");
            }
        }
    }

    let run = Run::new(3, 1);
    let fixture = &run.fixture;
    let mut extra = Fixture::next_block_body();
    extra.push(vec![0xc0]);
    let mut verifiers = Fixture::next_block_body();
    verifiers[1] = vec![0xc1, 0xc0];
    let mut transactions = Fixture::next_block_body();
    transactions[0] = vec![0xc1, 0x02];
    for (name, number, other) in [(cp1::BLOCK, 3, 4), (cp1::NEXT_BLOCK, 4, 3)] {
        for raw in [
            fixture.block_rlp(other, &Fixture::next_block_body()),
            fixture.block_rlp(number, &extra),
            fixture.block_rlp(number, &verifiers),
            fixture.block_rlp(number, &transactions),
            fixture.block_rlp(number, &[]),
            Vec::new(),
        ] {
            fixture.write_format_2(|_| {});
            std::fs::write(fixture.path(name), &raw).unwrap();
            fixture.write_manifest_2(|_| {});
            let (outcome, datadir_exists) = refusal_of(&run.genesis, fixture);
            let error = outcome.expect_err(name);
            assert!(error.contains(name) && !datadir_exists, "{error}");
        }
    }
}

/// `codes.bin` holds exactly the codes of the live accounts, in the order of
/// their hashes.
#[test]
fn a_format_2_bundle_holds_each_code_once_in_order() {
    // Accounts with codes of their own, two of them with the same.
    let run = Run::with_shape(
        3,
        1,
        fixture::Shape {
            codes: true,
            ..Default::default()
        },
    );
    let fixture = &run.fixture;
    let codes: Vec<_> = fixture.codes().into_iter().collect();
    assert!(codes.len() >= 3, "{}", codes.len());
    let record = |code: &[u8]| [&(code.len() as u32).to_le_bytes()[..], code].concat();
    let all: Vec<Vec<u8>> = codes.iter().map(|(_, code)| record(code)).collect();
    let join = |records: &[Vec<u8>]| records.concat();
    let whole = join(&all);

    let mut swapped = all.clone();
    swapped.swap(0, 1);
    let mut twice = all.clone();
    twice.insert(1, all[0].clone());
    let mut added: Vec<_> = codes
        .iter()
        .map(|(hash, code)| (*hash, code.to_vec()))
        .collect();
    added.push((keccak256(b"other"), b"other".to_vec()));
    added.sort();
    let added: Vec<_> = added.iter().map(|(_, code)| record(code)).collect();
    let too_long = (cp1::MAX_CODE_SIZE + 1).to_le_bytes().to_vec();
    let mut wrong = Vec::new();
    for (what, bytes, needle) in [
        ("swapped", join(&swapped), "not in ascending order"),
        ("twice", join(&twice), "stands twice"),
        ("without the first", join(&all[1..]), "is missing"),
        (
            "without the last",
            join(&all[..all.len() - 1]),
            "is missing",
        ),
        ("empty", Vec::new(), "is missing"),
        ("one more", join(&added), "no live account names the code"),
        ("three bytes left", [&whole[..], &[0; 3]].concat(), "is cut"),
        (
            "length 0",
            [&whole[..], &[0; 4]].concat(),
            "has the length 0",
        ),
        (
            "too long",
            [&whole[..], &too_long].concat(),
            "has the length 16777217",
        ),
        (
            "beyond the end",
            whole[..whole.len() - 1].to_vec(),
            "bytes are left",
        ),
    ] {
        fixture.write_format_2(|_| {});
        std::fs::write(fixture.path(cp1::CODES), &bytes).unwrap();
        fixture.write_manifest_2(|_| {});
        let (outcome, datadir_exists) = refusal_of(&run.genesis, fixture);
        if datadir_exists
            || !matches!(&outcome, Err(e) if e.contains(needle) && e.contains(cp1::CODES))
        {
            wrong.push(format!("{what}: datadir {datadir_exists}, {outcome:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    fixture.write_format_2(|_| {});
    assert_eq!(fixture.verify().unwrap().codes, Some(codes.len() as u64));
    run.init(&[], &[]).unwrap();
}

/// The lines of `state.jsonl` have one form in format 2. Format 1 takes the
/// same lines, except a slot key that is not 64 digits.
#[test]
fn the_rows_of_a_format_2_bundle_have_one_form() {
    let run = Run::new(3, 1);
    let fixture = &run.fixture;
    let text = std::fs::read_to_string(fixture.path(cp1::STATE)).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let at = lines
        .iter()
        .position(|line| line.contains("\"storage\":{\"0x"))
        .unwrap();
    let edit = |from: &str, to: &str| {
        assert!(lines[at].contains(from), "{from} in {}", lines[at]);
        let mut lines = lines.clone();
        let line = lines[at].replacen(from, to, 1);
        lines[at] = &line;
        lines.join("\n") + "\n"
    };
    let slot = "\"storage\":{\"0x";
    let zeros = "0".repeat(24);
    let first_value = lines[at]
        .split(slot)
        .nth(1)
        .unwrap()
        .split('"')
        .nth(2)
        .unwrap();
    let value = format!(":\"{first_value}\"");
    let short_value = format!(":\"0x{}\"", first_value[2..].trim_start_matches('0'));
    let address = format!(
        "\"address\":\"0x{}\"",
        alloy_primitives::hex::encode(
            serde_json::from_str::<serde_json::Value>(lines[at]).unwrap()["address"]
                .as_str()
                .unwrap()
                .parse::<Address>()
                .unwrap()
        )
    );
    let mut wrong = Vec::new();
    for (what, dump, needle, format_1_takes) in [
        (
            "an empty line",
            text.replacen('\n', "\n\n", 1),
            "the line is empty",
            true,
        ),
        (
            "no newline at the end",
            text.trim_end().to_owned(),
            "does not end with a newline",
            true,
        ),
        (
            "a key more in the root line",
            text.replacen("{\"root\"", "{\"more\":1,\"root\"", 1),
            "unknown field `more`",
            true,
        ),
        (
            "an unknown key",
            edit("{", "{\"more\":1,"),
            "unknown field `more`",
            true,
        ),
        (
            "a secret key",
            edit("{", &format!("{{\"secretKey\":\"0x{}\",", "11".repeat(32))),
            "unknown field `secretKey`",
            true,
        ),
        (
            "a key twice",
            edit("{", &format!("{{{address},")),
            "duplicate field",
            false,
        ),
        (
            "a short slot value",
            edit(&value, &short_value),
            "the slot value",
            true,
        ),
        (
            "a short slot key",
            edit(&format!("{slot}{zeros}"), slot),
            "is not 0x and 64 hex digits",
            false,
        ),
        (
            "a balance without 0x",
            edit("\"balance\":\"0x", "\"balance\":\""),
            "balance is",
            true,
        ),
        (
            "a null nonce",
            edit("\"nonce\":\"0x1\"", "\"nonce\":null"),
            "invalid type: null",
            false,
        ),
    ] {
        std::fs::write(fixture.path(cp1::STATE), dump).unwrap();
        fixture.write_format_2(|_| {});
        let (outcome, datadir_exists) = refusal_of(&run.genesis, fixture);
        if datadir_exists || !matches!(&outcome, Err(e) if e.contains(needle)) {
            wrong.push(format!("{what}: datadir {datadir_exists}, {outcome:?}"));
        }
        fixture.write_manifest(|_| {});
        let outcome = fixture.verify().map(drop).map_err(|e| format!("{e:#}"));
        if outcome.is_ok() != format_1_takes {
            wrong.push(format!("{what} in format 1: {outcome:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The name alone decides: a format 1 bundle with the parts of format 2 is
/// taken as format 1, and one line names the parts that were not looked at.
#[test]
fn a_format_1_bundle_with_parts_of_format_2_is_taken_with_one_line() {
    let run = Run::new(3, 1);
    let fixture = &run.fixture;
    let line = |fixture: &Fixture| {
        fixture
            .verify()
            .unwrap()
            .manifest
            .ignored_parts_line(fixture.dir.path())
    };
    assert_eq!(line(fixture), None);

    fixture.write_manifest(|m| {
        m.extra
            .insert(cp1::NEXT_STATE_ROOT.to_owned(), serde_json::json!(7));
    });
    let only_root = "bundle format n42-cp1-bundle/1: ignored and NOT checked: next_state_root";
    assert_eq!(line(fixture).as_deref(), Some(only_root));

    // No codes.bin of format 2, and block P with other bytes.
    std::fs::write(fixture.path(cp1::CODES), b"other").unwrap();
    fixture.write_manifest(|_| {});
    let only_codes = "bundle format n42-cp1-bundle/1: ignored and NOT checked: codes.bin";
    assert_eq!(line(fixture).as_deref(), Some(only_codes));
    fixture.write_manifest(|m| {
        let sum = cp1::sha256_file(&fixture.path(cp1::CODES)).unwrap();
        m.files_sha256.insert(cp1::CODES.to_owned(), sum);
        m.extra
            .insert(cp1::NEXT_STATE_ROOT.to_owned(), serde_json::json!(7));
    });
    let both =
        "bundle format n42-cp1-bundle/1: ignored and NOT checked: codes.bin, next_state_root";
    assert_eq!(line(fixture).as_deref(), Some(both));
    run.init(&[], &[]).unwrap();

    // Format 2 has no such line, and one that says its root was not checked.
    fixture.write_format_2(|_| {});
    let manifest = fixture.verify().unwrap().manifest;
    assert_eq!(manifest.ignored_parts_line(fixture.dir.path()), None);
    assert_eq!(
        manifest.next_state_root_line().unwrap(),
        format!(
            "bundle: next_state_root 0x{} (stated by the exporter, not verified: block P+1 was not run)",
            "5a".repeat(32)
        )
    );
}

/// The tree on disk must have the bundle's root and append position before it
/// gets the name a node start looks for.
#[test]
fn the_written_base_is_read_back_and_compared() {
    let run = Run::new(3, 1);
    let verified = run.fixture.verify().unwrap();
    let pivot = (verified.anchor.pivot.number(), verified.anchor.pivot.hash);
    let root = verified.anchor.next.header.header.state_root;
    let next_slot = verified.tree.next_slot();
    let base = run.root.path().join("base.qmdb");
    let written = write_qmdb_base(&base, &verified.tree, &run.fixture.chain, pivot, root).unwrap();
    assert!(!base.exists());
    check_qmdb_base(&written, pivot, root, next_slot).unwrap();
    for (pivot, root, next_slot) in [
        (pivot, root, next_slot + 1),
        (pivot, B256::repeat_byte(1), next_slot),
        ((pivot.0 + 1, pivot.1), root, next_slot),
    ] {
        let error = check_qmdb_base(&written, pivot, root, next_slot).unwrap_err();
        assert!(error.to_string().contains("reads back as"), "{error}");
    }
}

/// The step after which [`an_import_to_kill`] dies.
const KILL_AT: &str = "N42_TEST_KILL_AT";

pub(super) fn kill_at(done: &str) {
    if std::env::var(KILL_AT).is_ok_and(|step| step == done) {
        std::process::abort();
    }
}

/// The child process of the test below.
#[test]
#[ignore = "run by a_killed_import_is_not_startable"]
fn an_import_to_kill() {
    let args = std::env::var("N42_TEST_IMPORT_ARGS").unwrap();
    let args: Vec<String> = serde_json::from_str(&args).unwrap();
    let runner = reth_cli_runner::CliRunner::try_default_runtime().unwrap();
    cp1_init(Args::try_parse_from(args).unwrap(), runner.runtime(), &[]).unwrap();
}

/// Every file below `dir` with its size and time.
fn listing(dir: &Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten() {
        let entry = entry.unwrap();
        let data = entry.metadata().unwrap();
        found.push((entry.path(), data.len(), data.modified().unwrap()));
        if data.is_dir() {
            found.extend(listing(&entry.path()));
        }
    }
    found.sort();
    found
}

/// An import killed after any step leaves directories that a node start and a
/// second import refuse, with the node's directory in the datadir or beside
/// it. The finished one has no marker.
#[test]
fn a_killed_import_is_not_startable() {
    let source = include_str!("init_snapshot_main.rs");
    let mut steps: Vec<&str> = source
        .split("import_step(\"")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap())
        .collect();
    assert_eq!(steps.len(), 10, "{steps:?}");
    steps.extend(["synced", "a marker removed", "none"]);
    let fixture = Fixture::new(3, 1);
    let genesis = fixture.path("genesis.json");
    std::fs::write(&genesis, fixture::genesis_text(1144)).unwrap();
    fixture.write_next_block(&fixture.block_rlp(4, &Fixture::next_block_body()));
    let mut wrong = Vec::new();
    for beside in [false, true] {
        for step in &steps {
            let root = tempfile::tempdir().unwrap();
            let datadir = root.path().join("datadir");
            let node_dir = if beside {
                root.path().join("node")
            } else {
                datadir.clone()
            };
            let text = |path: &Path| path.to_str().unwrap().to_owned();
            let args = [
                "n42-init-snapshot".to_owned(),
                DB_MAX_SIZE.to_owned(),
                "--chain".to_owned(),
                text(&genesis),
                "--datadir".to_owned(),
                text(&datadir),
                "--n42-data-dir".to_owned(),
                text(&node_dir),
                "--bundle".to_owned(),
                text(fixture.dir.path()),
            ];
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact", "tests::an_import_to_kill"])
                .env(KILL_AT, step)
                .env(
                    "N42_TEST_IMPORT_ARGS",
                    serde_json::to_string(&args).unwrap(),
                )
                .output()
                .unwrap();
            // Without a directory beside it, its one marker was the last.
            let finished = *step == "none" || (*step == "a marker removed" && !beside);
            if output.status.success() != (*step == "none") {
                wrong.push(format!("{step}: the import ended with {}", output.status));
            }

            let start = cp1_import::refuse_unfinished_import(&[&datadir, &node_dir]);
            let before = listing(root.path());
            let runner = reth_cli_runner::CliRunner::try_default_runtime().unwrap();
            let again =
                cp1_init(Args::try_parse_from(&args).unwrap(), runner.runtime(), &[]).map(drop);
            let line =
                "did not finish (cp1-import-unfinished): delete the directory and import again";
            for (what, outcome) in [("start", start), ("import", again)] {
                let outcome = outcome.map_err(|error| format!("{error:#}"));
                let right = match (&outcome, finished) {
                    (Ok(()), true) => what == "start",
                    (Err(error), true) => what == "import" && error.contains("already holds"),
                    (Err(error), false) => error.contains(line),
                    (Ok(()), false) => false,
                };
                if !right {
                    wrong.push(format!("{step}, beside {beside}: {what}: {outcome:?}"));
                }
            }
            if listing(root.path()) != before {
                wrong.push(format!("{step}, beside {beside}: the second import wrote"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A bundle built one twig at a time is imported like any other.
#[test]
fn a_large_bundle_is_a_right_bundle() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("bundle");
    fixture::write_large_bundle(&dir, 5000, 7);
    let (outcome, _) = init_bundle(&dir.join("genesis.json"), &dir);
    let written = outcome.unwrap();
    assert_eq!(written.anchor.pivot_number, 3);
}

/// Writes a bundle of `N42_LARGE_ACCOUNTS` accounts, every seventh with a
/// slot, into the new directory `N42_LARGE_BUNDLE`, to measure an import.
#[test]
#[ignore = "writes a large bundle"]
fn write_a_large_bundle() {
    let accounts = std::env::var("N42_LARGE_ACCOUNTS").unwrap();
    let dir = PathBuf::from(std::env::var_os("N42_LARGE_BUNDLE").unwrap());
    fixture::write_large_bundle(&dir, accounts.parse().unwrap(), 7);
}
