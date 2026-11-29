//! AM41: reth's offline block-DB writers and the consensus data dir.
//!
//! These tests run the real `n42-node` binary.
//!
//! - On a Profile-1 chain the offline subcommands that move the block DB
//!   without the QMDB state commitment (rollbacks: `stage unwind|drop|run`,
//!   `db clear|drop`; advances: `import`, `import-era`, `init-state`,
//!   `download`, `db stage-checkpoints set`, `prune`) are refused before they open
//!   anything. QMDB lives under `N42_DATA_DIR`, which reth's CLI never opens.
//!   `init` stays allowed: it writes the genesis only.
//! - Where they stay allowed (non-Profile-1 chains), they run reth's own
//!   Ethereum components with only reth's `--datadir`. They never touch the
//!   AM35 vote/lock journal, the view snapshot or the QMDB files, even when
//!   `N42_DATA_DIR` and `--datadir` are the same directory (the
//!   `scripts/testnet.sh` layout).

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const BIN: &str = env!("CARGO_BIN_EXE_n42-node");

/// Consensus data dir files a rollback must leave byte-identical: the AM35
/// vote log, the durable lock, the view snapshot (current and timed-out
/// view), the block journal and the QMDB state.
const CONSENSUS_FILES: &[&str] = &[
    "vote_log.bin",
    "locked_qc.bin",
    "consensus_state.json",
    "blocks.journal",
    "native_headers.store",
    "gov5_qmdb_branches.bin",
    "gov5_qmdb_branches.wal",
];

fn write_consensus_files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::create_dir_all(dir).unwrap();
    CONSENSUS_FILES
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let bytes: Vec<u8> = (0..4096u32)
                .map(|n| (n.wrapping_mul(31).wrapping_add(i as u32 * 97) % 251) as u8)
                .collect();
            fs::write(dir.join(name), &bytes).unwrap();
            ((*name).to_owned(), bytes)
        })
        .collect()
}

fn assert_consensus_files_unchanged(dir: &Path, before: &BTreeMap<String, Vec<u8>>, step: &str) {
    for (name, bytes) in before {
        let now = fs::read(dir.join(name)).unwrap_or_else(|e| panic!("{step}: {name}: {e}"));
        assert!(&now == bytes, "{step}: {name} changed");
    }
}

/// The V1 Profile-1 test genesis with `chainId` replaced.
fn profile1_genesis(dir: &Path, chain_id: u64) -> PathBuf {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/n42-chainspec/testdata/profile1/V1/genesis_8s.json");
    let mut genesis: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(source).unwrap()).unwrap();
    genesis["config"]["chainId"] = chain_id.into();
    let path = dir.join(format!("genesis-{chain_id}.json"));
    fs::write(&path, serde_json::to_vec(&genesis).unwrap()).unwrap();
    path
}

fn run(args: &[&str], data_dir: &Path) -> Output {
    let mut command = Command::new(BIN);
    command.args(args).env("N42_DATA_DIR", data_dir);
    // Only the variables this test sets; a stray N42_* in the caller's shell
    // must not change the outcome.
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("N42_") {
            command.env_remove(&name);
        }
    }
    command.env("N42_DATA_DIR", data_dir);
    command.output().unwrap()
}

fn text(output: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn profile1_refuses_rollback_subcommands_before_opening_anything() {
    let tmp = tempfile::tempdir().unwrap();
    for chain_id in [1144u64, 4242] {
        let genesis = profile1_genesis(tmp.path(), chain_id);
        let genesis = genesis.to_str().unwrap();
        let consensus = tmp.path().join(format!("consensus-{chain_id}"));
        let before = write_consensus_files(&consensus);
        let reth = tmp.path().join(format!("reth-{chain_id}"));
        let reth_arg = reth.to_str().unwrap();
        let refused: &[&[&str]] = &[
            &[
                "stage",
                "unwind",
                "--datadir",
                reth_arg,
                "--chain",
                genesis,
                "num-blocks",
                "1",
            ],
            &[
                "stage",
                "unwind",
                "--datadir",
                reth_arg,
                "--chain",
                genesis,
                "to-block",
                "0",
            ],
            &[
                "stage",
                "drop",
                "--datadir",
                reth_arg,
                "--chain",
                genesis,
                "execution",
            ],
            &[
                "stage",
                "run",
                "--datadir",
                reth_arg,
                "--chain",
                genesis,
                "--from",
                "1",
                "--to",
                "2",
                "execution",
            ],
            &[
                "db",
                "--datadir",
                reth_arg,
                "--chain",
                genesis,
                "clear",
                "mdbx",
                "Headers",
            ],
            &[
                "db",
                "--datadir",
                reth_arg,
                "--chain",
                genesis,
                "drop",
                "--force",
            ],
            // Offline writes that advance the block DB without QMDB.
            &[
                "import",
                "--datadir",
                reth_arg,
                "--chain",
                genesis,
                "/nonexistent/blocks.rlp",
            ],
            &[
                "import-era",
                "--datadir",
                reth_arg,
                "--chain",
                genesis,
                "--path",
                "/nonexistent/era",
            ],
            &[
                "init-state",
                "--datadir",
                reth_arg,
                "--chain",
                genesis,
                "/nonexistent/state.jsonl",
            ],
            &[
                "download",
                "--datadir",
                reth_arg,
                "--chain",
                genesis,
                "--url",
                "http://127.0.0.1:9/none",
            ],
            &[
                "db",
                "--datadir",
                reth_arg,
                "--chain",
                genesis,
                "stage-checkpoints",
                "set",
                "--stage",
                "finish",
                "--block-number",
                "100",
            ],
            &["prune", "--datadir", reth_arg, "--chain", genesis],
        ];
        for args in refused {
            let output = run(args, &consensus);
            let step = format!("chain {chain_id}: {}", args.join(" "));
            assert_eq!(output.status.code(), Some(2), "{step}\n{}", text(&output));
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("refused on a Profile-1 chain (AM41)"),
                "{step}\n{}",
                text(&output)
            );
            assert!(
                !reth.exists(),
                "{step}: refused command created reth's datadir"
            );
            assert_consensus_files_unchanged(&consensus, &before, &step);
        }
        // A read-only db subcommand is not a rollback and still runs.
        for args in [
            &["init", "--datadir", reth_arg, "--chain", genesis][..],
            &["db", "--datadir", reth_arg, "--chain", genesis, "path"][..],
        ] {
            let args = [args, &["--log.file.max-files", "0"][..]].concat();
            let output = run(&args, &consensus);
            assert!(
                output.status.success(),
                "chain {chain_id}: {}\n{}",
                args.join(" "),
                text(&output)
            );
            assert_consensus_files_unchanged(&consensus, &before, &args.join(" "));
        }
    }
}

/// Where the rollback subcommands stay allowed (a non-Profile-1 chain), they
/// receive only reth's datadir and leave the consensus files alone. The
/// directories are the same here on purpose: the worst case, where only the
/// file names keep the two apart. (`stage drop execution` is left out: reth
/// itself fails it on a genesis-only DB; `headers` exercises the same path.)
#[test]
fn allowed_rollbacks_leave_the_consensus_journal_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("node");
    let before = write_consensus_files(&dir);
    let datadir = dir.to_str().unwrap();
    let steps: &[&[&str]] = &[
        &[
            "init",
            "--datadir",
            datadir,
            "--chain",
            "dev",
            "--log.file.max-files",
            "0",
        ],
        &[
            "stage",
            "drop",
            "--datadir",
            datadir,
            "--chain",
            "dev",
            "--log.file.max-files",
            "0",
            "headers",
        ],
        &[
            "stage",
            "unwind",
            "--datadir",
            datadir,
            "--chain",
            "dev",
            "--log.file.max-files",
            "0",
            "to-block",
            "0",
        ],
        &[
            "db",
            "--datadir",
            datadir,
            "--chain",
            "dev",
            "--log.file.max-files",
            "0",
            "clear",
            "mdbx",
            "Headers",
        ],
    ];
    for args in steps {
        let output = run(args, &dir);
        let step = args.join(" ");
        assert!(output.status.success(), "{step}\n{}", text(&output));
        assert_consensus_files_unchanged(&dir, &before, &step);
    }
    // reth wrote only its own entries beside the consensus files.
    let reth_owned = [
        "db",
        "static_files",
        "rocksdb",
        "reth.toml",
        "blobstore",
        "known-peers.json",
        "discovery-secret",
        "invalid_block_hooks",
        "pprof",
        "logs",
    ];
    for entry in fs::read_dir(&dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            CONSENSUS_FILES.contains(&name.as_str()) || reth_owned.contains(&name.as_str()),
            "unexpected entry {name} in the shared data dir"
        );
    }
}
