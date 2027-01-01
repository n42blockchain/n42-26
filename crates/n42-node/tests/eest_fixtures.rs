//! The Ethereum execution-spec fixtures (EEST) through this node's own
//! executor and import path, on a plain Ethereum chain (no `n42Profile`).
//!
//! The fixtures are not committed: `N42_EEST_FIXTURES` names a directory
//! holding `state_tests/` and `blockchain_tests/` (the `fixtures/` directory
//! of an execution-specs release archive). Unset, the tests are passed over
//! with a note, or fail where `N42_REQUIRE_CORPORA=1` is set. `totals.json`
//! in the directory (`{"state_tests": 16907, ...}`, counted from the files by
//! another program) gives the cases each suite must run.
//!
//! - `state_tests`: one transaction, decoded from its raw bytes, run by the
//!   block executor of [`N42EvmConfig`] without the block-level system
//!   calls. Checked: accepted or refused as the fixture says, the state root,
//!   the logs hash, and the receipt's status and gas. A refused transaction
//!   must leave the state root of the pre-state.
//! - `blockchain_tests`: the genesis goes through reth's genesis parser and
//!   `init_genesis` and must give the fixture's genesis hash. Every block is
//!   decoded from RLP and handed to reth's engine validator with the node's
//!   consensus, engine validator and EVM configuration, as the engine does
//!   with a downloaded block. Checked: every block accepted or refused as
//!   the fixture says, the hash of the last accepted block, and the accounts
//!   of the post-state.
//! - `blockchain_tests_engine`: the same with the `engine_newPayloadV5`
//!   parameters, which carry the block access list, and `V4` before the
//!   change to Amsterdam; checked too are the
//!   validator's version-specific fields.
//! - `transaction_tests`: raw transactions through the steps of
//!   `eth_sendRawTransaction`, on every fork the fixture names: admitted with
//!   the fixture's sender, or refused.
//! - `profile1_state_tests`, `profile1_transaction_tests`, `profile1_block_tests`:
//!   the same input under the rules of a Profile-1 chain, for Osaka and Amsterdam.
//! - `eest_engine_api` (ignored: they need `N42_EEST_NODE`, the node program):
//!   `blockchain_tests_engine` and `blockchain_tests_engine_reorg` against the
//!   program over HTTP: statuses, error codes, forkchoice, payload building,
//!   pool, receipts and logs. Ports from `N42_EEST_PORT` (24130), two a worker.
//!
//! `N42_EEST_FILTER` keeps the cases whose path or name contains the text,
//! `N42_EEST_THREADS` sets the workers (default 8). Each case that did not
//! pass is printed.
//!
//! An unoptimised build runs these tests with `RUST_MIN_STACK=67108864`.
//!
//! `N42_EEST_EXCEPTIONS` names a file of cases, one a line, that are known to
//! fail; each must fail, and any other failure counts.
//!
//! `N42_EEST_CONTROL=1` checks the checks: expected values are altered (a
//! state test's root, a blockchain test's last accepted block with another
//! state root, receipts root or gas used, a transaction's verdict, the answer
//! or the value each step of an Engine API case asks for), and every such
//! alteration must be caught.

use alloy_consensus::{Header, Transaction as _, TxLegacy, transaction::RlpEcdsaDecodableTx};
use alloy_eips::{
    eip2718::Decodable2718,
    eip7928::{BlockAccessIndex, BlockAccessList},
};
use alloy_genesis::Genesis;
use alloy_primitives::{Address, B256, Bytes, U256, hex, keccak256};
use alloy_rlp::Decodable;
use alloy_rpc_types_engine::{
    CancunPayloadFields, ExecutionData, ExecutionPayloadSidecar, ExecutionPayloadV1,
    ExecutionPayloadV2, ExecutionPayloadV3, ExecutionPayloadV4, PraguePayloadFields,
};
use evm2::{
    bytecode::Bytecode,
    evm::{AccountInfo, CacheDB, EmptyDB},
};
use n42_consensus::{N42Consensus, N42HeaderProfile};
use n42_execution::{N42EvmConfig, parallel_build::import_block};
use n42_node::{
    engine_types::N42EngineTypes,
    engine_validator::N42EngineValidator,
    native_pool::N42PooledTransaction,
    p1_admission,
    qmdb_state::{gov5_block_operations, gov5_qmdb_genesis_tree},
};
use n42_tx_types::{Block, N42Primitives, N42TxEnvelope};
use reth_chain_state::NewCanonicalChain;
use reth_chainspec::{ChainSpec, EthChainSpec};
use reth_engine_primitives::EngineApiValidator;
use reth_engine_tree::tree::{
    EngineApiTreeState, TreeConfig,
    payload_validator::{BasicEngineValidator, BlockOrPayload, TreeCtx},
};
use reth_evm::{
    ConfigureEvm,
    execute::{BasicBlockExecutor, BlockExecutor, BlockExecutorFactory, Executor},
};
use reth_evm_ethereum::EthBlockExecutionCtx;
use reth_payload_primitives::{EngineApiMessageVersion, PayloadOrAttributes};
use reth_primitives_traits::{Account, RecoveredBlock, SealedBlock, SignedTransaction};
use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
use reth_storage_api::StateProviderFactory;
use reth_transaction_pool::{
    PoolTransaction, TransactionOrigin, TransactionValidationOutcome, blobstore::InMemoryBlobStore,
    validate::EthTransactionValidatorBuilder,
};
use reth_trie_common::bundle_state::BundleState;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

#[path = "common/corpora.rs"]
mod corpora;
#[path = "common/eest_node.rs"]
mod eest_node;
#[path = "common/writable_chain.rs"]
mod writable_chain;

// ---- fixture values --------------------------------------------------------

fn text(value: &Value) -> &str {
    value
        .as_str()
        .unwrap_or_else(|| panic!("text expected: {value}"))
}

fn uint(value: &Value) -> U256 {
    U256::from_str_radix(text(value).trim_start_matches("0x"), 16).expect("a hex number")
}

fn number(value: &Value) -> u64 {
    uint(value).to()
}

fn bytes(value: &Value) -> Bytes {
    hex::decode(text(value)).expect("hex").into()
}

fn hash(value: &Value) -> B256 {
    text(value).parse().expect("32 bytes")
}

fn address(value: &str) -> Address {
    value.parse().expect("an address")
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct FixtureAccount {
    nonce: u64,
    balance: U256,
    code: Bytes,
    storage: BTreeMap<U256, U256>,
}

type State = BTreeMap<Address, FixtureAccount>;

fn state(value: &Value) -> State {
    value
        .as_object()
        .expect("accounts")
        .iter()
        .map(|(who, account)| {
            let storage = account["storage"]
                .as_object()
                .expect("storage")
                .iter()
                .map(|(slot, value)| (uint(&json!(slot)), uint(value)))
                .filter(|(_, value)| !value.is_zero())
                .collect();
            let account = FixtureAccount {
                nonce: number(&account["nonce"]),
                balance: uint(&account["balance"]),
                code: bytes(&account["code"]),
                storage,
            };
            (address(who), account)
        })
        .collect()
}

fn state_root(state: &State) -> B256 {
    reth_trie::test_utils::state_root(state.iter().map(|(who, account)| {
        let info = Account {
            nonce: account.nonce,
            balance: account.balance,
            bytecode_hash: (!account.code.is_empty()).then(|| keccak256(&account.code)),
        };
        let storage: Vec<_> = account
            .storage
            .iter()
            .map(|(slot, value)| (B256::from(*slot), *value))
            .collect();
        (*who, (info, storage))
    }))
}

// ---- the chain -------------------------------------------------------------

/// The forks before the merge, and their fields in a genesis.
const OLD_FORKS: [(&str, &[&str]); 9] = [
    ("Frontier", &[]),
    ("Homestead", &["homesteadBlock"]),
    ("TangerineWhistle", &["eip150Block"]),
    ("SpuriousDragon", &["eip155Block", "eip158Block"]),
    ("Byzantium", &["byzantiumBlock"]),
    (
        "ConstantinopleFix",
        &["constantinopleBlock", "petersburgBlock"],
    ),
    ("Istanbul", &["istanbulBlock", "muirGlacierBlock"]),
    ("Berlin", &["berlinBlock"]),
    (
        "London",
        &["londonBlock", "arrowGlacierBlock", "grayGlacierBlock"],
    ),
];

/// The `config` of a genesis for a network of the fixtures: a fork's name, or
/// `<fork>To<fork>AtTime15k`. The parameters of `AmsterdamBPO…` are those of
/// a blob change on top of Amsterdam, named `bpo3` here.
fn fork_config(network: &str) -> Result<Value, String> {
    const NEW_FORKS: [&str; 9] = [
        "paris", "shanghai", "cancun", "prague", "osaka", "bpo1", "bpo2", "bpo3", "bpo4",
    ];
    let mut config = json!({
        "daoForkSupport": true,
        "depositContractAddress": "0x00000000219ab540356cbb839cbe05303d7705fa",
    });
    let old = OLD_FORKS.iter().position(|(name, _)| *name == network);
    for (_, names) in &OLD_FORKS[..=old.unwrap_or(OLD_FORKS.len() - 1)] {
        for name in *names {
            config[*name] = json!(0);
        }
    }
    if old.is_some() {
        return Ok(config);
    }
    config["mergeNetsplitBlock"] = json!(0);
    config["terminalTotalDifficulty"] = json!(0);
    config["terminalTotalDifficultyPassed"] = json!(true);

    let (first, second) = match network.strip_suffix("AtTime15k") {
        Some(pair) => {
            let (first, second) = pair.split_once("To").ok_or("a transition without 'To'")?;
            (first, Some(second.to_lowercase()))
        }
        None => (network, None),
    };
    // Every fork up to `fork`; Amsterdam follows the second blob change.
    let up_to = |fork: &str| -> Result<Vec<&str>, String> {
        let known = NEW_FORKS.iter().position(|name| *name == fork);
        Ok(match (known, fork) {
            (Some(last), _) => NEW_FORKS[..=last].to_vec(),
            (None, "amsterdam") => [&NEW_FORKS[..7], &["amsterdam"]].concat(),
            _ => return Err(format!("network {network}")),
        })
    };
    let first = first.to_lowercase();
    let mut forks = if first.starts_with("amsterdambpo") {
        [up_to("amsterdam")?, vec!["bpo3"]].concat()
    } else {
        up_to(&first)?
    };
    let before = forks.len();
    match second.as_deref() {
        None => {}
        Some("bpoincrease" | "bpodecrease") => forks.push("bpo3"),
        Some(second) => {
            forks = up_to(second)?;
            if forks.len() != before + 1 {
                return Err(format!("network {network}"));
            }
        }
    }
    for (index, fork) in forks.iter().enumerate().skip(1) {
        config[format!("{fork}Time")] = json!(if index < before { 0 } else { 15_000 });
    }
    Ok(config)
}

/// The genesis file a node would be given for the fixture: `config` from the
/// network name and the blob schedule, the header fields, and the pre-state.
fn genesis(network: &str, config: &Value, header: &Value, pre: &State) -> Result<Genesis, String> {
    let mut out = fork_config(network)?;
    out["chainId"] = json!(number(&config["chainid"]));
    let mut schedule = serde_json::Map::new();
    for (fork, blobs) in config["blobSchedule"].as_object().into_iter().flatten() {
        // Amsterdam has no parameters of its own, and the official simulators
        // leave its entry out (execution-specs `helpers/ruleset.py`).
        if fork == "Amsterdam" {
            continue;
        }
        let fork = if fork.starts_with("AmsterdamBPO") {
            "bpo3".into()
        } else {
            fork.to_lowercase()
        };
        schedule.insert(
            fork,
            json!({
                "target": number(&blobs["target"]),
                "max": number(&blobs["max"]),
                "baseFeeUpdateFraction": number(&blobs["baseFeeUpdateFraction"]),
            }),
        );
    }
    out["blobSchedule"] = Value::Object(schedule);
    let alloc: serde_json::Map<_, _> = pre
        .iter()
        .map(|(who, account)| {
            let storage: serde_json::Map<_, _> = account
                .storage
                .iter()
                .map(|(slot, value)| {
                    (
                        B256::from(*slot).to_string(),
                        json!(B256::from(*value).to_string()),
                    )
                })
                .collect();
            let account = json!({
                "nonce": format!("{:#x}", account.nonce),
                "balance": format!("{:#x}", account.balance),
                "code": account.code.to_string(),
                "storage": storage,
            });
            (who.to_string(), account)
        })
        .collect();
    let mut genesis = json!({ "config": out, "alloc": alloc });
    for (ours, theirs) in [
        ("nonce", "nonce"),
        ("timestamp", "timestamp"),
        ("extraData", "extraData"),
        ("gasLimit", "gasLimit"),
        ("difficulty", "difficulty"),
        ("mixHash", "mixHash"),
        ("coinbase", "coinbase"),
        ("baseFeePerGas", "baseFeePerGas"),
        ("excessBlobGas", "excessBlobGas"),
        ("blobGasUsed", "blobGasUsed"),
        ("slotNumber", "slotNumber"),
    ] {
        if let Some(value) = header.get(theirs) {
            let value = text(value);
            // Fixtures pad numbers to whole bytes; a genesis has quantities.
            let quantity = !matches!(ours, "nonce" | "extraData" | "mixHash" | "coinbase");
            genesis[ours] = if quantity {
                json!(format!("{:#x}", uint(&json!(value))))
            } else {
                json!(value)
            };
        }
    }
    serde_json::from_value(genesis).map_err(|error| format!("genesis: {error}"))
}

// ---- outcomes --------------------------------------------------------------

/// The text of an error without its values, to count one cause once.
fn cause(error: &str) -> String {
    let mut out = String::new();
    let mut in_value = false;
    for word in error.split_inclusive(|c: char| !c.is_ascii_alphanumeric()) {
        let body = word.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
        let is_value = body.starts_with(|c: char| c.is_ascii_digit());
        if is_value {
            if !in_value {
                out.push('#');
            }
            out.push_str(&word[body.len()..]);
        } else {
            out.push_str(word);
        }
        in_value = is_value && word.len() == body.len();
    }
    out.chars().take(220).collect()
}

#[derive(Default)]
struct Report {
    passed: usize,
    excepted: usize,
    failures: Vec<(String, String)>,
    /// (what the fixture expects, what this node said) for refused input.
    refusals: BTreeMap<(String, String), usize>,
}

type Refusals = Vec<(String, String)>;

fn json_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|entry| entry.expect("entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            json_files(&path, out);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            out.push(path);
        }
    }
}

fn threads() -> u16 {
    std::env::var("N42_EEST_THREADS").map_or(8, |n| n.parse().expect("threads"))
}

/// Runs every case under `suite` and reports; `run` may panic, which fails
/// its case only.
fn run_suite(suite: &str, run: impl Fn(&Value, &mut Refusals) -> Result<(), String> + Sync) {
    let Some(root) = corpora::directory("N42_EEST_FIXTURES") else {
        return;
    };
    let filter = std::env::var("N42_EEST_FILTER").unwrap_or_default();
    let threads = threads();
    let excepted = std::env::var("N42_EEST_EXCEPTIONS").map_or_else(
        |_| String::new(),
        |file| std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("{file}: {e}")),
    );
    let excepted: HashSet<String> = excepted.lines().map(str::to_owned).collect();
    let mut files = Vec::new();
    json_files(&root.join(suite), &mut files);
    let (next, report) = (AtomicUsize::new(0), Mutex::new(Report::default()));
    std::panic::set_hook(Box::new(|_| {}));
    std::thread::scope(|scope| {
        for _ in 0..threads {
            std::thread::Builder::new()
                .stack_size(64 << 20)
                .spawn_scoped(scope, || {
                    while let Some(path) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let cases: BTreeMap<String, Value> =
                            serde_json::from_slice(&std::fs::read(path).expect("fixture"))
                                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                        let short = path
                            .strip_prefix(&root)
                            .unwrap_or(path)
                            .display()
                            .to_string();
                        for (name, mut case) in cases {
                            case["name"] = json!(name);
                            let id = format!("{short} {name}");
                            if !id.contains(&filter) {
                                continue;
                            }
                            let mut refusals = Vec::new();
                            let ran = std::panic::catch_unwind(AssertUnwindSafe(|| {
                                run(&case, &mut refusals)
                            }));
                            let outcome = ran.unwrap_or_else(|panic| {
                                let said = panic
                                    .downcast_ref::<String>()
                                    .cloned()
                                    .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                                    .unwrap_or_default();
                                Err(format!("panic: {said}"))
                            });
                            let mut report = report.lock().expect("report");
                            for (expected, said) in refusals {
                                *report.refusals.entry((expected, cause(&said))).or_default() += 1;
                            }
                            match outcome {
                                Ok(()) if excepted.contains(&name) => {
                                    report
                                        .failures
                                        .push((id, "passed, but is an exception".into()));
                                }
                                Ok(()) => report.passed += 1,
                                Err(_) if excepted.contains(&name) => report.excepted += 1,
                                Err(error) => report.failures.push((id, error)),
                            }
                        }
                    }
                })
                .expect("worker");
        }
    });
    let _ = std::panic::take_hook();
    let mut report = report.into_inner().expect("report");
    report.failures.sort();
    let mut causes: HashMap<String, usize> = HashMap::new();
    for (_, error) in &report.failures {
        *causes.entry(cause(error)).or_default() += 1;
    }
    let mut causes: Vec<_> = causes.into_iter().collect();
    causes.sort_by_key(|(cause, count)| (std::cmp::Reverse(*count), cause.clone()));
    for ((expected, said), count) in &report.refusals {
        println!("refused {count:>6}  {expected}  <-  {said}");
    }
    for (cause, count) in &causes {
        println!("failed  {count:>6}  {cause}");
    }
    let (passed, failed, excepted) = (report.passed, report.failures.len(), report.excepted);
    println!(
        "{suite}: files {} passed {passed} failed {failed} skipped 0 exceptions {excepted}",
        files.len()
    );
    for (id, error) in &report.failures {
        println!("{id}: {error}");
    }
    if filter.is_empty() {
        let totals = std::fs::read(root.join("totals.json")).expect("totals.json");
        let totals: Value = serde_json::from_slice(&totals).expect("totals.json");
        assert_eq!(
            json!(passed + failed + excepted),
            totals[suite],
            "cases of {suite}"
        );
    }
    assert!(passed + failed > 0, "no case ran");
    assert_eq!(failed, 0, "cases failed");
}

fn control() -> bool {
    std::env::var("N42_EEST_CONTROL").is_ok_and(|value| value == "1")
}

// ---- state tests -----------------------------------------------------------

fn database(state: &State) -> CacheDB<EmptyDB> {
    let mut db = CacheDB::new(EmptyDB::default());
    for (who, account) in state {
        let mut info = AccountInfo {
            balance: account.balance,
            nonce: account.nonce,
            ..Default::default()
        };
        if !account.code.is_empty() {
            info.code_hash = keccak256(&account.code);
            info.code = Some(Bytecode::new_raw(account.code.clone()));
        }
        db.insert_account_info(who, info);
        for (slot, value) in &account.storage {
            db.insert_account_storage(who, slot, value);
        }
    }
    db
}

struct Executed {
    state: State,
    bundle: BundleState,
    logs: B256,
    success: bool,
    gas_used: u64,
}

/// `pre` with the changes of `bundle`.
fn apply(pre: &State, bundle: &BundleState) -> State {
    let mut state = pre.clone();
    for (who, change) in &bundle.state {
        let Some(info) = &change.info else {
            state.remove(who);
            continue;
        };
        let account = state.entry(*who).or_default();
        if change.was_destroyed() {
            account.storage.clear();
        }
        account.nonce = info.nonce;
        account.balance = info.balance;
        if keccak256(&account.code) != info.code_hash {
            account.code = bundle
                .contracts
                .get(&info.code_hash)
                .map(|code| code.original_bytes())
                .unwrap_or_default();
        }
        for (slot, value) in &change.storage {
            if value.present_value.is_zero() {
                account.storage.remove(slot);
            } else {
                account.storage.insert(*slot, value.present_value);
            }
        }
    }
    state
}

/// Runs the raw transaction over `pre` with the node's block executor;
/// `Err` is the refusal.
fn execute(
    config: &N42EvmConfig,
    header: &Header,
    pre: &State,
    raw: &[u8],
) -> Result<Executed, String> {
    let mut rest = raw;
    let tx = N42TxEnvelope::decode_2718(&mut rest).map_err(|e| format!("decode: {e}"))?;
    if !rest.is_empty() {
        return Err("decode: trailing bytes".into());
    }
    let tx = tx
        .try_into_recovered()
        .map_err(|_| "no sender: signature".to_owned())?;
    let env = config
        .evm_env(header)
        .map_err(|e| format!("environment: {e}"))?;
    let evm = config.evm_with_env(database(pre), env);
    let context = EthBlockExecutionCtx {
        tx_count_hint: Some(1),
        parent_hash: B256::ZERO,
        parent_beacon_block_root: None,
        ommers: &[],
        withdrawals: None,
        extra_data: Bytes::new(),
        slot_number: header.slot_number,
    };
    let mut executor = config
        .block_executor_factory()
        .create_executor(evm, context);
    executor
        .execute_transaction(tx)
        .map_err(|e| e.to_string())?;
    let receipt = executor.receipts().first().expect("one receipt").clone();
    let bundle = executor.into_state();
    let state = apply(pre, &bundle);
    Ok(Executed {
        state,
        bundle,
        logs: keccak256(alloy_rlp::encode(&receipt.logs)),
        success: receipt.success,
        gas_used: receipt.cumulative_gas_used,
    })
}

fn state_test(case: &Value, refusals: &mut Refusals) -> Result<(), String> {
    let pre = state(&case["pre"]);
    let env = &case["env"];
    let header = Header {
        beneficiary: address(text(&env["currentCoinbase"])),
        gas_limit: number(&env["currentGasLimit"]),
        number: number(&env["currentNumber"]),
        timestamp: number(&env["currentTimestamp"]),
        mix_hash: env.get("currentRandom").map_or(B256::ZERO, hash),
        difficulty: env.get("currentDifficulty").map_or(U256::ZERO, uint),
        base_fee_per_gas: env.get("currentBaseFee").map(number),
        excess_blob_gas: env.get("currentExcessBlobGas").map(number),
        slot_number: env.get("slotNumber").map(number),
        ..Default::default()
    };
    for (network, cases) in case["post"].as_object().expect("post") {
        let genesis = genesis(
            network,
            &case["config"],
            &json!({ "gasLimit": "0x1" }),
            &pre,
        )?;
        let config = N42EvmConfig::new(Arc::new(ChainSpec::from(genesis)));
        for (index, post) in cases.as_array().expect("cases").iter().enumerate() {
            let mut root = hash(&post["hash"]);
            if control() {
                root.0[31] ^= 1;
            }
            let ran = execute(&config, &header, &pre, &bytes(&post["txbytes"]));
            let checked = check_state_case(post, root, &pre, ran, refusals);
            let checked = match (control(), checked) {
                (true, Ok(())) => Err("control: an altered root was not caught".into()),
                (true, Err(error)) if error.starts_with("state root") => Ok(()),
                (_, checked) => checked,
            };
            checked.map_err(|error| format!("{network}[{index}] {error}"))?;
        }
    }
    Ok(())
}

fn check_state_case(
    post: &Value,
    root: B256,
    pre: &State,
    ran: Result<Executed, String>,
    refusals: &mut Refusals,
) -> Result<(), String> {
    let expected = post.get("expectException").map(text);
    let (after, logs) = match (expected, ran) {
        (Some(expected), Ok(_)) => return Err(format!("accepted, expected {expected}")),
        (None, Err(error)) => return Err(format!("refused: {error}")),
        (Some(expected), Err(error)) => {
            refusals.push((expected.to_owned(), error));
            (
                pre.clone(),
                keccak256(alloy_rlp::encode(Vec::<alloy_primitives::Log>::new())),
            )
        }
        (None, Ok(executed)) => {
            // Releases before the change to Amsterdam give no receipt here.
            if let Some(receipt) = post.get("receipt") {
                let gas = number(&receipt["cumulativeGasUsed"]);
                // Before Byzantium a receipt has the state root instead, checked below.
                let success = receipt.get("status").map(|s| s.as_bool().expect("status"));
                if success.is_some_and(|success| executed.success != success) {
                    return Err(format!("status {} expected {success:?}", executed.success));
                }
                if executed.gas_used != gas {
                    return Err(format!("gas {} expected {gas}", executed.gas_used));
                }
            }
            (executed.state, executed.logs)
        }
    };
    if logs != hash(&post["logs"]) {
        return Err(format!("logs hash {logs} expected {}", post["logs"]));
    }
    let got = state_root(&after);
    if got != root {
        return Err(format!("state root {got} expected {root}"));
    }
    Ok(())
}

/// The state tests of Osaka and Amsterdam as transactions of a Profile-1 block (standard
/// P1-EEST-1): the answers are the fixture's, and the QMDB root is compared between the clients.
/// `N42_P1_EEST_LINES` names the file for the lines, one a case: name, index, `ok`, `revert` or
/// `refused`, gas used, root. Blob transactions are left out. Needs the whole release in
/// `N42_EEST_FIXTURES` and `N42_EEST_FILTER=state_tests/for_`.
#[test]
fn profile1_state_tests() {
    let Some(out) = std::env::var_os("N42_P1_EEST_LINES") else {
        return;
    };
    let specs = [
        ("Osaka", profile1_spec(false)),
        ("Amsterdam", profile1_spec(true)),
    ];
    let lines = Mutex::new(Vec::new());
    let by_rule = [AtomicUsize::new(0), AtomicUsize::new(0)];
    let ran = std::panic::catch_unwind(AssertUnwindSafe(|| {
        run_suite("state_tests", |case, refusals| {
            for (network, spec) in &specs {
                let posts = case["post"][network].as_array().into_iter().flatten();
                for (index, post) in posts.enumerate() {
                    if text(&post["txbytes"]).starts_with("0x03") {
                        continue;
                    }
                    let header = profile1_header(&case["env"]);
                    let (line, checked) = profile1_state_case(spec, case, post, &header, refusals)?;
                    lines
                        .lock()
                        .expect("lines")
                        .push(format!("{} {index} {line}\n", text(&case["name"])));
                    let Err(error) = checked else { continue };
                    // A difference by rule goes away with the fixture's own slot or PREVRANDAO.
                    let (mut slot, mut random) = (header.clone(), header);
                    slot.slot_number = case["env"].get("slotNumber").map(number);
                    random.mix_hash = hash(&case["env"]["currentRandom"]);
                    let rule = [slot, random].iter().position(|header| {
                        profile1_state_case(spec, case, post, header, refusals)
                            .is_ok_and(|(_, checked)| checked.is_ok())
                    });
                    by_rule[rule.ok_or(error)?].fetch_add(1, Ordering::Relaxed);
                }
            }
            Ok(())
        });
    }));
    let mut lines = lines.into_inner().expect("lines");
    lines.sort();
    let text = lines.concat();
    std::fs::write(out, &text).expect("the lines");
    assert_eq!(lines.len(), 30_027, "cases");
    assert!(ran.is_ok(), "cases differ from the fixture");
    assert_eq!(
        by_rule.map(AtomicUsize::into_inner),
        [13, 36],
        "slot, PREVRANDAO"
    );
    // A root, or the gas of a refused case, is in no fixture: the sum that all clients have.
    assert_eq!(
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&text)),
        "3443d328f9a7576e9c75ec49fe22ff97f5c4a461ec713ec5bd5ed96dfc27849c",
        "the lines"
    );
}

/// The block tests of Osaka and Amsterdam with several transactions in a block, as Profile-1
/// blocks (standard P1-EEST-2): one after the other, and with the head's transfers side by side
/// where that road takes the block. `N42_P1_EEST_BLOCK_LINES` names the file for the lines, one a
/// block: name, place, `ok`, gas used, receipts root, QMDB root. Needs the whole
/// release in `N42_EEST_FIXTURES` and `N42_EEST_FILTER=blockchain_tests/for_`.
#[test]
fn profile1_block_tests() {
    let Some(out) = std::env::var_os("N42_P1_EEST_BLOCK_LINES") else {
        return;
    };
    let specs = [
        ("Osaka", profile1_spec(false)),
        ("Amsterdam", profile1_spec(true)),
    ];
    let (lines, roads) = (Mutex::new(Vec::new()), Mutex::new(BTreeMap::new()));
    let ran = std::panic::catch_unwind(AssertUnwindSafe(|| {
        run_suite("blockchain_tests", |case, _| {
            let spec = specs
                .iter()
                .find(|(network, _)| case["network"] == *network);
            let blocks = case["blocks"].as_array().expect("blocks");
            let transactions = |block: &Value| block["transactions"].as_array().map_or(0, Vec::len);
            let blob = |block: &Value| {
                let all = block["transactions"].as_array();
                all.is_some_and(|all| all.iter().any(|tx| tx["type"] == "0x03"))
            };
            let withdrawals = |block: &Value| {
                block["withdrawals"]
                    .as_array()
                    .is_some_and(|all| !all.is_empty())
            };
            match spec {
                Some((_, spec))
                    if !text(&case["name"]).contains("state_test")
                        && blocks.iter().any(|block| transactions(block) > 1)
                        && !blocks.iter().any(|block| {
                            block.get("expectException").is_some()
                                || blob(block)
                                || withdrawals(block)
                        }) =>
                {
                    profile1_blocks(spec, case, blocks, &lines, &roads)
                }
                _ => Ok(()),
            }
        });
    }));
    let roads = roads.into_inner().expect("roads");
    println!("blocks by road, a reason where the fast one declines: {roads:?}");
    let mut lines = lines.into_inner().expect("lines");
    lines.sort();
    let text = lines.concat();
    std::fs::write(out, &text).expect("the lines");
    assert_eq!(lines.len(), 1783, "blocks");
    assert_eq!(roads["fast"], 10, "blocks on the fast road");
    assert!(ran.is_ok(), "blocks differ from the fixture");
    assert_eq!(
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&text)),
        "3da321bbcde872030e87bccaa277d7055edeba74a6b15eca66f7e03987ecc56b",
        "the lines"
    );
}

/// Runs the blocks of a case one on the other.
fn profile1_blocks(
    spec: &Arc<ChainSpec>,
    case: &Value,
    blocks: &[Value],
    lines: &Mutex<Vec<String>>,
    roads: &Mutex<BTreeMap<&'static str, usize>>,
) -> Result<(), String> {
    let mut before = state(&case["pre"]);
    let at_start = genesis(
        "Osaka",
        &case["config"],
        &json!({ "gasLimit": "0x1" }),
        &before,
    )?;
    let mut tree = gov5_qmdb_genesis_tree(&at_start).map_err(|error| error.to_string())?;
    let config = N42EvmConfig::new(spec.clone());
    let mut hashes = BTreeMap::from([(0, hash(&case["genesisBlockHeader"]["hash"]))]);
    let mut differs = Ok(());
    for (place, block) in blocks.iter().enumerate() {
        let theirs = Block::decode(&mut bytes(&block["rlp"]).as_ref())
            .map_err(|error| format!("block {place}: {error}"))?;
        let number = theirs.header.number;
        let header = Header {
            parent_hash: theirs.header.parent_hash,
            beneficiary: theirs.header.beneficiary,
            gas_limit: theirs.header.gas_limit,
            number,
            timestamp: theirs.header.timestamp,
            base_fee_per_gas: theirs.header.base_fee_per_gas,
            excess_blob_gas: Some(0),
            blob_gas_used: Some(0),
            parent_beacon_block_root: Some(B256::ZERO),
            slot_number: Some(number),
            ..Default::default()
        };
        let senders = theirs.body.transactions.iter().map(|tx| tx.try_recover());
        let senders = senders
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        let body = alloy_consensus::BlockBody {
            transactions: theirs.body.transactions,
            ommers: Vec::new(),
            withdrawals: Some(Default::default()),
        };
        let ours = RecoveredBlock::new_unhashed(Block { header, body }, senders);
        let parent = || {
            let mut db = database(&before);
            for n in number.saturating_sub(256)..number {
                let hash = hashes.get(&n).copied().unwrap_or_default();
                db.insert_block_hash(&U256::from(n), &hash);
            }
            db
        };
        let serial = BasicBlockExecutor::new(config.clone(), parent())
            .execute(&ours)
            .map_err(|error| format!("block {place} refused: {error}"))?;
        let changes = |bundle: &BundleState| {
            let mut all = gov5_block_operations(bundle, &[], spec.as_ref(), ours.timestamp);
            all.sort_by_key(|operation| operation.key);
            all
        };
        let road = match import_block(&config, &ours, parent(), &|| Some(parent())) {
            Ok((fast, _))
                if fast.result != serial.result
                    || changes(&fast.state) != changes(&serial.state) =>
            {
                return Err(format!("block {place}: the roads differ"));
            }
            Ok(_) => "fast",
            Err(refused) => refused.reason(),
        };
        *roads.lock().expect("roads").entry(road).or_default() += 1;
        tree.apply_sorted_ops(changes(&serial.state))
            .map_err(|error| error.to_string())?;
        let receipts = &serial.result.receipts;
        let root = n42_network::gov5_native_receipts_root(receipts);
        lines.lock().expect("lines").push(format!(
            "{} {place} ok {} {root} {}\n",
            text(&case["name"]),
            serial.result.gas_used,
            B256::from(tree.root())
        ));
        for (at, (receipt, want)) in receipts
            .iter()
            .zip(block["receipts"].as_array().into_iter().flatten())
            .enumerate()
        {
            let ours = (receipt.success, receipt.cumulative_gas_used);
            let theirs = (
                want["status"].as_bool().expect("status"),
                crate::number(&want["cumulativeGasUsed"]),
            );
            if ours != theirs && differs.is_ok() {
                differs = Err(format!(
                    "block {place} receipt {at}: {ours:?}, expected {theirs:?}"
                ));
            }
        }
        hashes.insert(number, hash(&block["blockHeader"]["hash"]));
        before = apply(&before, &serial.state);
    }
    differs
}

/// gov5's standard genesis as a chain with the fixtures' id 1.
fn profile1_spec(amsterdam: bool) -> Arc<ChainSpec> {
    let mut raw: Value = serde_json::from_str(include_str!(
        "../testdata/profile1/gov5/V10/standard_genesis.json"
    ))
    .expect("the genesis");
    raw["config"]["chainId"] = json!(1);
    raw["config"]["amsterdamTime"] = json!(if amsterdam { 0 } else { u32::MAX });
    let (spec, _, _) = n42_chainspec::profile1::profile1_chain_spec(&raw).expect("Profile 1");
    Arc::new(spec)
}

/// The block of a case. Profile 1's own: PREVRANDAO 0, the slot is the number, no blobs.
fn profile1_header(env: &Value) -> Header {
    Header {
        beneficiary: address(text(&env["currentCoinbase"])),
        gas_limit: number(&env["currentGasLimit"]),
        number: number(&env["currentNumber"]),
        timestamp: number(&env["currentTimestamp"]),
        base_fee_per_gas: Some(number(&env["currentBaseFee"])),
        excess_blob_gas: Some(0),
        slot_number: Some(number(&env["currentNumber"])),
        ..Default::default()
    }
}

/// The case's line without its name, and whether the answers are the fixture's.
fn profile1_state_case(
    spec: &Arc<ChainSpec>,
    case: &Value,
    post: &Value,
    header: &Header,
    refusals: &mut Refusals,
) -> Result<(String, Result<(), String>), String> {
    let pre = state(&case["pre"]);
    let at_start = genesis(
        "Osaka",
        &case["config"],
        &json!({ "gasLimit": "0x1" }),
        &pre,
    )?;
    let mut tree = gov5_qmdb_genesis_tree(&at_start).map_err(|error| error.to_string())?;
    let config = N42EvmConfig::new(spec.clone());
    let ran = execute(&config, header, &pre, &bytes(&post["txbytes"]));
    let (status, gas, after) = match &ran {
        Err(_) => ("refused", 0, &pre),
        Ok(ran) => {
            let changes = gov5_block_operations(&ran.bundle, &[], spec.as_ref(), header.timestamp);
            tree.apply_sorted_ops(changes)
                .map_err(|error| error.to_string())?;
            let status = if ran.success { "ok" } else { "revert" };
            (status, ran.gas_used, &ran.state)
        }
    };
    let line = format!("{status} {gas} {}", B256::from(tree.root()));
    let want = state(&post["state"]);
    let other = after
        .keys()
        .chain(want.keys())
        .find(|&who| after.get(who) != want.get(who));
    if let Some(who) = other {
        let error = format!(
            "account {who}: {:?}, expected {:?}",
            after.get(who),
            want.get(who)
        );
        return Ok((line, Err(error)));
    }
    // The accounts are compared; the fixture's root is Merkle's.
    let root = state_root(after);
    Ok((line, check_state_case(post, root, &pre, ran, refusals)))
}

#[test]
fn eest_state_tests() {
    run_suite("state_tests", state_test);
}

// ---- blockchain tests ------------------------------------------------------

/// One block of a case as the engine is given it (or why it could not even be
/// read), and the exception the fixture expects.
struct Step {
    input: Result<BlockOrPayload<N42EngineTypes>, String>,
    version: EngineApiMessageVersion,
    expected: Option<String>,
}

/// The control's alterations: another state root, receipts root, gas used.
/// Each is sealed again, so only the engine's own result can tell.
fn altered(
    input: &BlockOrPayload<N42EngineTypes>,
) -> Vec<(&'static str, BlockOrPayload<N42EngineTypes>)> {
    ["state root", "receipts root", "gas used"]
        .into_iter()
        .map(|what| {
            let other = match input {
                BlockOrPayload::Block(block) => {
                    let mut other = block.block().clone().into_block();
                    match what {
                        "state root" => other.header.state_root.0[31] ^= 1,
                        "receipts root" => other.header.receipts_root.0[31] ^= 1,
                        _ => other.header.gas_used ^= 1,
                    }
                    BlockOrPayload::Block(SealedBlock::seal_slow(other).into())
                }
                BlockOrPayload::Payload(data) => {
                    let mut other = data.clone();
                    let v1 = other.payload.as_v1_mut();
                    match what {
                        "state root" => v1.state_root.0[31] ^= 1,
                        "receipts root" => v1.receipts_root.0[31] ^= 1,
                        _ => v1.gas_used ^= 1,
                    }
                    let header = other.clone().into_block_raw().expect("a block").header;
                    other.payload.set_block_hash(header.hash_slow());
                    BlockOrPayload::Payload(other)
                }
            };
            (what, other)
        })
        .collect()
}

/// Whether a refusal names a reason that this node names itself, in the words Hive knows.
fn named(expected: &str, said: &str) -> bool {
    match expected {
        "BlockException.SYSTEM_CONTRACT_EMPTY" => {
            said.contains("system contract") && said.contains("has no code")
        }
        "BlockException.INVALID_BLOCK_ACCESS_LIST" => [
            "failed to decode block access list",
            "block access list hash mismatch",
            "not found in BAL",
        ]
        .iter()
        .any(|words| said.contains(words)),
        _ => true,
    }
}

/// Imports the steps in order on a fresh chain from the case's genesis.
fn follow(case: &Value, steps: Vec<Step>, refusals: &mut Refusals) -> Result<(), String> {
    let pre = state(&case["pre"]);
    let genesis = genesis(
        text(&case["network"]),
        &case["config"],
        &case["genesisBlockHeader"],
        &pre,
    )?;
    let spec = Arc::new(ChainSpec::from(genesis));
    let genesis_hash = hash(&case["genesisBlockHeader"]["hash"]);
    if spec.genesis_hash() != genesis_hash {
        return Err(format!(
            "genesis hash {} expected {genesis_hash}",
            spec.genesis_hash()
        ));
    }
    let fatal = |what: &str, error: &dyn std::fmt::Debug| format!("{what}: {error:?}");
    let (factory, writer) = writable_chain::factory_and_writer(spec.clone());
    let overlay = factory.overlay_manager().clone();
    reth_db_common::init::init_genesis(&factory).map_err(|e| fatal("init", &e))?;
    let (provider, writer) =
        writable_chain::provider_and_writer(&factory, writer).map_err(|e| fatal("provider", &e))?;
    let canonical = provider.canonical_in_memory_state();
    // One engine per case, many at once: the size of the cache changes no result.
    let config = TreeConfig::default().with_cross_block_cache_size(1 << 20);
    let mut tree = EngineApiTreeState::new(
        10,
        10,
        config.invalid_header_hit_eviction_threshold(),
        spec.sealed_genesis_header().num_hash(),
        overlay.clone(),
    );
    let validator = N42EngineValidator::new(spec.clone(), N42HeaderProfile::Ethereum);
    let mut engine = BasicEngineValidator::new(
        provider.clone(),
        Arc::new(N42Consensus::new(spec.clone())),
        N42EvmConfig::new(spec.clone()),
        validator.clone(),
        config,
        Box::new(reth_engine_primitives::NoopInvalidBlockHook::default()),
        overlay,
        reth_tasks::Runtime::test(),
    );
    let mut import = |input: BlockOrPayload<N42EngineTypes>, version| {
        if let BlockOrPayload::Payload(data) = &input {
            EngineApiValidator::<N42EngineTypes>::validate_version_specific_fields(
                &validator,
                version,
                PayloadOrAttributes::from_execution_payload(data),
            )
            .map_err(|error| format!("version fields: {error}"))?;
        }
        engine
            .validate_block_with_state::<N42EngineTypes>(input, TreeCtx::new(&mut tree, &canonical))
            .map(|checked| checked.executed_block)
            .map_err(|error| error.to_string())
    };

    let last_valid = steps.iter().rposition(|step| step.expected.is_none());
    let mut head = genesis_hash;
    for (index, step) in steps.into_iter().enumerate() {
        let Step {
            input,
            version,
            expected,
        } = step;
        if control() && Some(index) == last_valid {
            let valid = input
                .as_ref()
                .map_err(|error| format!("block {index} {error}"))?;
            for (what, other) in altered(valid) {
                match import(other, version) {
                    Ok(_) => return Err(format!("control: another {what} was accepted")),
                    Err(error) => refusals.push((format!("control: another {what}"), error)),
                }
            }
        }
        match (expected, input.and_then(|input| import(input, version))) {
            (Some(expected), Ok(_)) => {
                return Err(format!("block {index} accepted, expected {expected}"));
            }
            (Some(expected), Err(error)) => {
                if !named(&expected, &error) {
                    return Err(format!("block {index}: expected {expected}, said {error}"));
                }
                refusals.push((expected, error));
            }
            (None, Err(error)) => return Err(format!("block {index} refused: {error}")),
            (None, Ok(executed)) => {
                let block = executed.recovered_block();
                head = block.hash();
                let mut writer = writer.borrow_mut();
                writer.update_chain(NewCanonicalChain::Commit {
                    new: vec![executed.clone()],
                });
                writer.set_canonical_head(block.clone_sealed_header());
            }
        }
    }
    if head != hash(&case["lastblockhash"]) {
        return Err(format!(
            "last block {head} expected {}",
            case["lastblockhash"]
        ));
    }
    let after = provider
        .state_by_block_hash(head)
        .map_err(|e| fatal("state", &e))?;
    for (who, want) in state(&case["postState"]) {
        let account = after
            .basic_account(&who)
            .map_err(|e| fatal("account", &e))?
            .unwrap_or_default();
        let code = after
            .account_code(&who)
            .map_err(|e| fatal("code", &e))?
            .map(|code| code.original_bytes())
            .unwrap_or_default();
        if (account.nonce, account.balance, &code) != (want.nonce, want.balance, &want.code) {
            return Err(format!("post-state account {who} differs"));
        }
        for (slot, value) in want.storage {
            let got = after
                .storage(who, slot.into())
                .map_err(|e| fatal("storage", &e))?;
            if got.unwrap_or_default() != value {
                return Err(format!("post-state slot {slot:#x} of {who} differs"));
            }
        }
    }
    Ok(())
}

fn blockchain_test(case: &Value, refusals: &mut Refusals) -> Result<(), String> {
    let steps = case["blocks"]
        .as_array()
        .expect("blocks")
        .iter()
        .map(|block| {
            let rlp = bytes(&block["rlp"]);
            let mut rest = rlp.as_ref();
            let input = match SealedBlock::<Block>::decode(&mut rest) {
                Ok(block) if rest.is_empty() => Ok(BlockOrPayload::Block(block.into())),
                Ok(_) => Err("decode: trailing bytes".to_owned()),
                Err(error) => Err(format!("decode: {error}")),
            };
            Step {
                input,
                version: EngineApiMessageVersion::V5,
                expected: block.get("expectException").map(|e| text(e).to_owned()),
            }
        });
    follow(case, steps.collect(), refusals)
}

fn payload_test(case: &Value, refusals: &mut Refusals) -> Result<(), String> {
    follow(case, payload_steps(case), refusals)
}

fn payload_steps(case: &Value) -> Vec<Step> {
    let payloads = case["engineNewPayloads"].as_array().expect("payloads");
    let steps = payloads.iter().map(|call| {
        let version = match text(&call["newPayloadVersion"]) {
            "1" => EngineApiMessageVersion::V1,
            "2" => EngineApiMessageVersion::V2,
            "3" => EngineApiMessageVersion::V3,
            "4" => EngineApiMessageVersion::V4,
            "5" => EngineApiMessageVersion::V5,
            other => panic!("engine_newPayloadV{other} is not mapped"),
        };
        let params = call["params"].as_array().expect("params").as_slice();
        let read = || -> serde_json::Result<ExecutionData> {
            let payload = params[0].clone();
            let payload = match version {
                EngineApiMessageVersion::V1 | EngineApiMessageVersion::V2
                    if payload.get("withdrawals").is_none() =>
                {
                    serde_json::from_value::<ExecutionPayloadV1>(payload)?.into()
                }
                EngineApiMessageVersion::V1 | EngineApiMessageVersion::V2 => {
                    serde_json::from_value::<ExecutionPayloadV2>(payload)?.into()
                }
                EngineApiMessageVersion::V3 | EngineApiMessageVersion::V4 => {
                    serde_json::from_value::<ExecutionPayloadV3>(payload)?.into()
                }
                _ => serde_json::from_value::<ExecutionPayloadV4>(payload)?.into(),
            };
            let cancun = |hashes: &Value, root: &Value| -> serde_json::Result<_> {
                Ok(CancunPayloadFields {
                    versioned_hashes: serde_json::from_value(hashes.clone())?,
                    parent_beacon_block_root: serde_json::from_value(root.clone())?,
                })
            };
            let sidecar = match params {
                [_] => ExecutionPayloadSidecar::none(),
                [_, hashes, root] => ExecutionPayloadSidecar::v3(cancun(hashes, root)?),
                [_, hashes, root, requests] => ExecutionPayloadSidecar::v4(
                    cancun(hashes, root)?,
                    PraguePayloadFields {
                        requests: serde_json::from_value(requests.clone())?,
                    },
                ),
                _ => panic!("{} parameters", params.len()),
            };
            Ok(ExecutionData { payload, sidecar })
        };
        Step {
            version,
            input: read()
                .map(BlockOrPayload::Payload)
                .map_err(|error| format!("parameters: {error}")),
            expected: call.get("validationError").map(|e| text(e).to_owned()),
        }
    });
    steps.collect()
}

/// [`run_suite`] inside a tokio runtime, which reth's engine asks for.
fn run_engine_suite(suite: &str, run: impl Fn(&Value, &mut Refusals) -> Result<(), String> + Sync) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let handle = runtime.handle().clone();
    run_suite(suite, move |case, refusals| {
        let _entered = handle.enter();
        run(case, refusals)
    });
}

// ---- transactions ----------------------------------------------------------

/// An access list that breaks a rule of its own is the reason of the refusal, and only then. The
/// case is EEST's `test_bal_invalid_tx_order` (v21.0.3): two transfers, whose indexes are swapped
/// in the list.
#[test]
fn an_access_list_is_named_only_for_its_own_fault() {
    let case: Value =
        serde_json::from_str(include_str!("../testdata/eest/bal_invalid_tx_order.json"))
            .expect("the case");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let _entered = runtime.enter();
    // What is said of the case's block after `change`; "accepted" if nothing is.
    let said = |change: &dyn Fn(&mut ExecutionPayloadV4, &mut BlockAccessList)| {
        let mut steps = payload_steps(&case);
        let Ok(BlockOrPayload::Payload(data)) = &mut steps[0].input else {
            panic!("the payload");
        };
        let payload = data.payload.as_v4_mut().expect("a payload of Amsterdam");
        let mut list = BlockAccessList::decode(&mut payload.block_access_list.as_ref()).unwrap();
        change(payload, &mut list);
        payload.block_access_list = alloy_rlp::encode(&list).into();
        let sealed = data.clone().into_block_raw().expect("a block").header;
        data.payload.set_block_hash(sealed.hash_slow());
        steps[0].expected = Some("a reason".to_owned());
        let mut refusals = Vec::new();
        match follow(&case, steps, &mut refusals) {
            Ok(()) => refusals.remove(0).1,
            Err(error) if error.starts_with("block 0 accepted") => "accepted".to_owned(),
            Err(error) => panic!("{error}"),
        }
    };
    let right = |list: &mut BlockAccessList| {
        let swap = |index: &mut BlockAccessIndex| {
            if (1..=2).contains(&index.get()) {
                *index = BlockAccessIndex::new(3 - index.get());
            }
        };
        for account in list {
            account
                .balance_changes
                .iter_mut()
                .for_each(|c| swap(&mut c.block_access_index));
            account
                .nonce_changes
                .iter_mut()
                .for_each(|c| swap(&mut c.block_access_index));
        }
    };
    let own = "failed to decode block access list";

    assert_eq!(said(&|_, list| right(list)), "accepted");
    let swapped = said(&|_, _| ());
    assert!(
        swapped.contains(own) && swapped.contains("appears after"),
        "{swapped}"
    );

    // In order, but not what the block does.
    let value = said(&|_, list| {
        right(list);
        let last = list
            .iter_mut()
            .rev()
            .find_map(|a| a.balance_changes.last_mut());
        last.expect("a balance").post_balance += U256::ONE;
    });
    assert!(value.contains("block access list hash mismatch"), "{value}");

    let accounts = said(&|_, list| {
        right(list);
        list.swap(0, 1);
    });
    assert!(
        accounts.contains("block access list hash mismatch"),
        "{accounts}"
    );

    // The right list, and a transaction that comes again: its nonce is the reason.
    let nonce = said(&|payload, list| {
        right(list);
        let transactions = &mut payload
            .payload_inner
            .payload_inner
            .payload_inner
            .transactions;
        transactions.push(transactions[0].clone());
    });
    assert!(nonce.contains("nonce"), "{nonce}");
    assert!(
        !nonce.contains("access list") && !nonce.contains("BAL"),
        "{nonce}"
    );

    // Out of order and over the gas limit too: the limit is the reason, as before.
    let long = said(&|_, list| {
        let first = list.first_mut().expect("an account");
        first.storage_reads = (0..60_001).map(U256::from).collect();
    });
    assert!(long.contains("item cost exceeds gas limit"), "{long}");

    // Out of order, and not the block that its hash names.
    let mut steps = payload_steps(&case);
    if let Ok(BlockOrPayload::Payload(data)) = &mut steps[0].input {
        data.payload.set_block_hash(B256::repeat_byte(1));
    }
    let mut refusals = Vec::new();
    steps[0].expected = Some("a reason".to_owned());
    follow(&case, steps, &mut refusals).unwrap();
    assert!(
        refusals[0].1.contains("block hash mismatch"),
        "{}",
        refusals[0].1
    );
}

/// A genesis at `fork`, from Frontier on; the pool's rules ask for nothing else.
fn fork_genesis(fork: &str) -> Result<Genesis, String> {
    let mut config = fork_config(fork)?;
    config["chainId"] = json!(1);
    let genesis =
        json!({ "config": config, "alloc": {}, "gasLimit": "0x1c9c380", "difficulty": "0x0" });
    serde_json::from_value(genesis).map_err(|error| format!("genesis: {error}"))
}

/// The steps of `eth_sendRawTransaction`: decode, recover the sender, validate
/// for the pool. The sender has the transaction's nonce and every coin, so
/// that only the transaction itself decides.
fn admit(raw: &[u8], spec: Arc<ChainSpec>, rules: p1_admission::Rules) -> Result<Address, String> {
    let tx = N42TxEnvelope::decode_2718_exact(raw)
        .map_err(|error| {
            // The envelope names no reason for a legacy transaction.
            match TxLegacy::rlp_decode_signed(&mut &raw[..]) {
                Err(reason) if raw.first().is_none_or(|first| *first >= 0xc0) => {
                    format!("{error} Legacy: {reason}")
                }
                _ => error.to_string(),
            }
        })?
        .try_into_recovered()
        .map_err(|_| "no sender".to_owned())?;
    let sender = tx.signer();
    let tx = N42PooledTransaction::try_from_consensus(tx).map_err(|error| error.to_string())?;
    let provider = MockEthProvider::<N42Primitives>::new()
        .with_chain_spec(spec.clone())
        .with_genesis_block();
    provider.add_account(sender, ExtendedAccount::new(tx.nonce(), U256::MAX));
    let mut validator = EthTransactionValidatorBuilder::new(provider, N42EvmConfig::new(spec))
        .build::<N42PooledTransaction, _>(InMemoryBlobStore::default());
    validator.set_additional_stateless_validation(p1_admission::stateless_validation(rules));
    match validator.validate_one(TransactionOrigin::External, tx) {
        TransactionValidationOutcome::Valid { .. } => Ok(sender),
        TransactionValidationOutcome::Invalid(_, error) => Err(error.to_string()),
        TransactionValidationOutcome::Error(_, error) => panic!("the validator failed: {error}"),
    }
}

/// One transaction by its raw bytes, admitted or refused as the fixture says.
fn transaction_test(case: &Value, refusals: &mut Refusals, profile1: bool) -> Result<(), String> {
    let raw = bytes(&case["txbytes"]);
    let results = case["result"].as_object().ok_or("no result")?;
    if results.is_empty() {
        return Err("no result".into());
    }
    for (fork, expected) in results {
        let mut sender = expected.get("sender").map(|sender| address(text(sender)));
        if control() {
            sender = sender.is_none().then_some(Address::ZERO);
        }
        let (spec, rules) = if profile1 {
            let (Some(amsterdam), rules) = (
                ["Osaka", "Amsterdam"].iter().position(|name| name == fork),
                p1_admission::Rules {
                    profile1,
                    ..Default::default()
                },
            ) else {
                continue;
            };
            (profile1_spec(amsterdam == 1), rules)
        } else {
            let genesis = fork_genesis(fork).unwrap_or_else(|e| panic!("{e}"));
            (Arc::new(ChainSpec::from(genesis)), Default::default())
        };
        let said = admit(&raw, spec, rules);
        if (said.as_ref().ok() == sender.as_ref()) == control() {
            return Err(format!("{fork}: {said:?}, expected {sender:?}"));
        }
        if let (Err(said), Some(exception)) = (said, expected["exception"].as_str()) {
            refusals.push((exception.to_owned(), said));
        }
    }
    Ok(())
}

#[test]
fn eest_transaction_tests() {
    run_suite("transaction_tests", |case, refusals| {
        transaction_test(case, refusals, false)
    });
}

/// The same on Profile 1, for the two forks whose rules it has.
#[test]
fn profile1_transaction_tests() {
    run_suite("transaction_tests", |case, refusals| {
        transaction_test(case, refusals, true)
    });
}

#[test]
fn eest_blockchain_tests() {
    run_engine_suite("blockchain_tests", blockchain_test);
}

#[test]
fn eest_blockchain_tests_payloads() {
    run_engine_suite("blockchain_tests_engine", payload_test);
}

#[test]
#[ignore = "needs N42_EEST_NODE, the node program"]
fn eest_engine_api_payloads() {
    eest_node::ports(threads());
    run_suite("blockchain_tests_engine", eest_node::payloads);
}

#[test]
#[ignore = "needs N42_EEST_NODE, the node program"]
fn eest_engine_api_reorg() {
    eest_node::ports(threads());
    run_suite("blockchain_tests_engine_reorg", eest_node::reorg);
}
