//! CP1 init end to end on a fixture bundle: the datadir it writes, what the
//! node reads back from it, and the refusals that need a datadir.

use super::*;
use crate::cp1::fixture::{Fixture, genesis_text};
use reth_provider::HeaderProvider;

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
