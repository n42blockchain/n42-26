//! n42-rs's Profile-1 includability vectors (r5) through the IMPORT path:
//! each vector as a committed block, through the gov5 wire decode
//! (`decode_profile1_block_rlp`), the Engine payload
//! (`build_gov5_gossip_execution_data`) and reth's engine
//! (`BasicEngineValidator::validate_block_with_state` with N42's consensus,
//! engine validator and QMDB state-root strategy), as in `profile1_import.rs`.
//! The vote rules (the deferred check) are not run: the outcome is the
//! import's alone.
//!
//! The parent is the vector's: a block 1 under the vector's fixed hash on top
//! of a genesis whose alloc holds the vector's `parentState`, its result (the
//! `executed` fields) filed for the deferred-field comparison. The genesis is
//! V10's standard genesis on the vectors' slot grid (`genesisTimestamp`,
//! `blockIntervalMs`, the vector's `maxBlockBytes`). Before the engine, what
//! every orchestrator intake path does: the block must be the named one
//! (`votedBlockHash`, the committed / proposed hash) and its header must pass
//! the import gate (`validate_profile1_header`; all but the vectors' zero
//! seal). The committee-evidence link is emulated with the vector's
//! `committeeLink`; `committee_evidence_with_the_node_pool` runs the node's
//! real pool on it.
//!
//! `all_vectors_through_the_import` runs every vector, each in its own
//! process (the executed-fields registry and the installed Profile-1
//! configuration are process-wide), and asserts each outcome;
//! `P1_IMPORT_OUT` names a JSON results file; `P1_IMPORT_VECTORS` names
//! another vector file (default: the r5 copy here).
//!
//! Schema 4 gives each vector its expected IMPORT outcome (`import.result`:
//! accept / refuse, no id), which binds; the vote `expected` is the vote
//! side's. An `open` vector binds nothing: the harness reports the import
//! outcome and, when it imports, the post-state balance of each account the
//! vector's parent state holds at 2^256 - 1, the full-state QMDB root this
//! node computes for the block (`compute_and_commit_own`, filed as the
//! block's executed `stateRoot`) and the header `stateRoot` the import
//! validates (the parent's, deferred execution depth 1).
//!
//! Schema 5 turns round 4's two open vectors into accept / accept (draft
//! section 2.2: a balance credit saturates at 2^256 - 1), each with an
//! `expectedPostStateRoot`, the QMDB root of the whole post-state as a fresh
//! forest. The harness checks it against its fresh-forest root, and the
//! credited balance against 2^256 - 1
//! (`saturation_vectors_post_state_root`, and in `all_vectors_through_the_import`).

use alloy_consensus::Header;
use alloy_primitives::{B256, Bytes, U256};
use n42_chainspec::profile1::{N42Profile, Profile1Header};
use n42_consensus::N42HeaderProfile;
use n42_execution::N42EvmConfig;
use n42_node::{
    engine_types::N42EngineTypes, engine_validator::N42EngineValidator,
    qmdb_state_root::Gov5QmdbStateRootStore,
};
use n42_tx_types::Block;
use reth_chain_state::{ExecutedBlock, NewCanonicalChain};
use reth_chainspec::ChainSpec;
use reth_engine_tree::tree::{
    EngineApiTreeState, TreeConfig,
    payload_validator::{BasicEngineValidator, BlockOrPayload, TreeCtx},
};
use reth_primitives_traits::{RecoveredBlock, SealedBlock, SealedHeader};
use reth_provider::{
    providers::BlockchainProvider, test_utils::create_test_provider_factory_with_node_types,
};
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn vectors_path() -> PathBuf {
    std::env::var("P1_IMPORT_VECTORS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            manifest().join(
            "../n42-consensus-service/testdata/p1_includability/p1_includability_vectors_r5.json",
        )
        })
}

fn vectors() -> Value {
    serde_json::from_slice(&std::fs::read(vectors_path()).expect("the vector file")).expect("json")
}

/// The body's transactions: the raw list, or the expansion of its
/// `transactionTemplate` (EIP-1559, nonce `nonceStart + i`, signed by
/// `keys[from]` with RFC 6979 ECDSA), checked against `first` / `last`.
fn transactions(file: &Value, vector: &Value) -> Vec<Bytes> {
    use alloy_consensus::SignableTransaction as _;
    use alloy_eips::eip2718::Encodable2718 as _;
    let body = &vector["body"];
    if let Some(raw) = body["transactions"].as_array() {
        return raw.iter().map(hex_bytes).collect();
    }
    let template = &body["transactionTemplate"];
    assert_eq!(template["type"], "0x2", "an EIP-1559 template");
    assert_eq!(template["accessList"], Value::Array(Vec::new()));
    let secret = hex_b256(&file["keys"][template["from"].as_str().expect("from")]["secret"]);
    let q = |field: &str| quantity(&template[field]);
    let transactions: Vec<Bytes> = (0..q("count"))
        .map(|i| {
            let tx = alloy_consensus::TxEip1559 {
                chain_id: q("chainId"),
                nonce: q("nonceStart") + i,
                gas_limit: q("gas"),
                max_fee_per_gas: q("maxFeePerGas").into(),
                max_priority_fee_per_gas: q("maxPriorityFeePerGas").into(),
                to: alloy_primitives::TxKind::Call(
                    template["to"].as_str().expect("to").parse().expect("to"),
                ),
                value: template["value"]
                    .as_str()
                    .expect("value")
                    .parse()
                    .expect("value"),
                access_list: Default::default(),
                input: hex_bytes(&template["input"]),
            };
            let signature = reth_primitives_traits::crypto::secp256k1::sign_message(
                secret,
                tx.signature_hash(),
            )
            .expect("sign");
            alloy_consensus::TxEnvelope::from(tx.into_signed(signature))
                .encoded_2718()
                .into()
        })
        .collect();
    assert_eq!(transactions.first(), Some(&hex_bytes(&template["first"])));
    assert_eq!(transactions.last(), Some(&hex_bytes(&template["last"])));
    transactions
}

fn hex_bytes(value: &Value) -> Bytes {
    value.as_str().expect("hex").parse().expect("bytes")
}

fn hex_b256(value: &Value) -> B256 {
    value.as_str().expect("hex").parse().expect("b256")
}

fn quantity(value: &Value) -> u64 {
    value.as_u64().unwrap_or_else(|| {
        value
            .as_str()
            .expect("quantity")
            .parse::<U256>()
            .expect("u256")
            .to()
    })
}

/// The wire block `[header, transactions, verifiers, rewards(, zkproof)]`.
fn wire_block(vector: &Value, transactions: &[Bytes]) -> Vec<u8> {
    use alloy_rlp::{Encodable as _, Header as RlpHeader};
    let list = |items: &[Vec<u8>]| {
        let payload: Vec<u8> = items.concat();
        let mut out = Vec::new();
        RlpHeader {
            list: true,
            payload_length: payload.len(),
        }
        .encode(&mut out);
        out.extend_from_slice(&payload);
        out
    };
    let string = |bytes: &Bytes| {
        let mut out = Vec::new();
        bytes.encode(&mut out);
        out
    };
    let body = &vector["body"];
    let transactions: Vec<Vec<u8>> = transactions.iter().map(string).collect();
    let verifiers: Vec<Vec<u8>> = body["verifiers"]
        .as_array()
        .expect("verifiers")
        .iter()
        .map(|item| hex_bytes(item).to_vec())
        .collect();
    let rewards: Vec<Vec<u8>> = body["rewards"]
        .as_array()
        .expect("rewards")
        .iter()
        .map(|reward| {
            let address: alloy_primitives::Address = reward["address"]
                .as_str()
                .expect("address")
                .parse()
                .expect("address");
            let amount: U256 = reward["amount"]
                .as_str()
                .expect("amount")
                .parse()
                .expect("amount");
            let (mut a, mut b) = (Vec::new(), Vec::new());
            address.encode(&mut a);
            amount.encode(&mut b);
            list(&[a, b])
        })
        .collect();
    let mut items = vec![
        hex_bytes(&vector["header"]["rlp"]).to_vec(),
        list(&transactions),
        list(&verifiers),
        list(&rewards),
    ];
    if !body["zkproof"].is_null() {
        items.push(string(&hex_bytes(&body["zkproof"])));
    }
    list(&items)
}

/// V10's standard genesis on the vectors' grid, with `parentState` added.
fn genesis(file: &Value, vector: &Value) -> Value {
    let path = manifest().join("testdata/profile1/gov5/V10/standard_genesis.json");
    let mut genesis: Value =
        serde_json::from_slice(&std::fs::read(path).expect("genesis")).expect("json");
    let chain = &file["chain"];
    genesis["timestamp"] = Value::from(format!("{:#x}", quantity(&chain["genesisTimestamp"])));
    genesis["config"]["hotstuff"]["blockIntervalMs"] = chain["blockIntervalMs"].clone();
    genesis["config"]["hotstuff"]["maxBlockBytes"] = vector["maxBlockBytes"].clone();
    for (address, account) in vector["parentState"].as_object().expect("state") {
        let mut entry = serde_json::json!({
            "balance": account["balance"],
            "nonce": account["nonce"],
        });
        let code = hex_bytes(&account["code"]);
        if !code.is_empty() {
            entry["code"] = account["code"].clone();
        }
        genesis["alloc"][address] = entry;
    }
    genesis
}

/// The reth header gate without B2: the vectors carry a zero seal (the
/// orchestrator gate, `gate_verdict`, is run the same way).
#[derive(Debug)]
struct UnsealedGate(Arc<dyn n42_consensus::Profile1HeaderCheck>);

impl n42_consensus::Profile1HeaderCheck for UnsealedGate {
    fn check_header_against_parent(
        &self,
        header: &Header,
        hash: B256,
        parent: &Header,
        parent_hash: B256,
    ) -> Result<(), n42_consensus::Profile1GateRefusal> {
        match self
            .0
            .check_header_against_parent(header, hash, parent, parent_hash)
        {
            Err(refusal) if refusal.to_string().contains("(B2)") => Ok(()),
            verdict => verdict,
        }
    }
}

/// What an imported block left behind, for an open or saturation vector's
/// report.
struct Imported {
    block_hash: B256,
    header_state_root: B256,
    /// The post-state balance of each account the parent state holds at
    /// 2^256 - 1: the execution output's (`Some`), or `None` when the output
    /// does not carry the account (the block left it unchanged, so its
    /// post-state balance is the parent's).
    credited: Vec<(alloy_primitives::Address, Option<U256>)>,
    /// The QMDB store's root for the block, and for its parent (the
    /// genesis alloc with the vector's parent state).
    qmdb_root: Option<B256>,
    parent_qmdb_root: B256,
    /// The block's own executed `stateRoot`, as filed for its child.
    executed_state_root: Option<B256>,
    /// The QMDB root of the whole post-state built as a fresh forest (the
    /// genesis allocation with the vector's parent state and the block's
    /// changes, through `gov5_qmdb_genesis_tree`): the form n42-rs's
    /// `p1_open_vectors.rs` reports, comparable between clients that build
    /// it the same way. The incremental root above is what a live chain
    /// carries.
    fresh_forest_root: B256,
}

/// `genesis`'s allocation with `state` (the block's execution output)
/// applied: the block's post-state as an allocation.
fn post_state_genesis(
    genesis: &alloy_genesis::Genesis,
    state: &reth_trie_common::bundle_state::BundleState,
) -> alloy_genesis::Genesis {
    let mut post = genesis.clone();
    for (address, account) in &state.state {
        let Some(info) = &account.info else {
            post.alloc.remove(address);
            continue;
        };
        let entry = post.alloc.entry(*address).or_default();
        entry.balance = info.balance;
        entry.nonce = Some(info.nonce);
        let storage = entry.storage.get_or_insert_with(Default::default);
        for (slot, value) in &account.storage {
            let key = B256::from(slot.to_be_bytes::<32>());
            if value.present_value.is_zero() {
                storage.remove(&key);
            } else {
                storage.insert(key, B256::from(value.present_value.to_be_bytes::<32>()));
            }
        }
        if storage.is_empty() {
            entry.storage = None;
        }
    }
    post
}

/// The import verdict on one vector: `Ok` when the block imports.
fn import(file: &Value, vector: &Value) -> Result<Imported, String> {
    let (spec, config, genesis_header) =
        n42_chainspec::profile1::profile1_chain_spec(&genesis(file, vector))
            .map_err(|error| format!("genesis: {error}"))?;
    let _ = n42_chainspec::profile1::install_n42_profile(Some(N42Profile::Profile1));
    let _ = n42_chainspec::profile1::install_profile1_config(config.clone());
    let spec: Arc<ChainSpec> = Arc::new(spec);
    let genesis_hash = genesis_header.hash();
    n42_consensus::remember_gov5_native_header(&genesis_header.encode());

    // The vector's parent: block 1 under its fixed hash.
    let p = &vector["parent"];
    let parent_hash = hex_b256(&p["hash"]);
    let parent_header = Header {
        parent_hash: genesis_hash,
        ommers_hash: B256::ZERO,
        beneficiary: genesis_header.header.beneficiary,
        state_root: genesis_header.header.state_root,
        number: quantity(&p["number"]),
        timestamp: quantity(&p["timestamp"]),
        gas_limit: quantity(&p["gasLimit"]),
        gas_used: quantity(&p["gasUsed"]),
        base_fee_per_gas: Some(quantity(&p["baseFeePerGas"])),
        withdrawals_root: genesis_header.header.withdrawals_root,
        blob_gas_used: Some(0),
        excess_blob_gas: Some(0),
        parent_beacon_block_root: Some(B256::ZERO),
        requests_hash: genesis_header.header.requests_hash,
        slot_number: Some(quantity(&p["number"])),
        extra_data: n42_chainspec::profile1::profile1_extra(1, &[]),
        ..Default::default()
    };
    assert_eq!(parent_header.number, 1, "the vectors' parent is block 1");
    let executed = &p["executed"];
    let _ = n42_consensus::remember_executed_fields(
        parent_hash,
        n42_consensus::ExecutedFields {
            state_root: hex_b256(&executed["stateRoot"]),
            receipts_root: hex_b256(&executed["receiptsRoot"]),
            logs_bloom: executed["logsBloom"]
                .as_str()
                .expect("bloom")
                .parse()
                .expect("bloom"),
            gas_used: quantity(&executed["gasUsed"]),
            requests_hash: hex_b256(&executed["requestsHash"]),
        },
    );

    let factory = create_test_provider_factory_with_node_types::<n42_node::N42Node>(spec.clone());
    reth_db_common::init::init_genesis(&factory).map_err(|e| format!("init: {e}"))?;
    let overlay = factory.overlay_manager().clone();
    let provider = BlockchainProvider::new(factory.clone()).map_err(|e| e.to_string())?;
    let tree = n42_node::qmdb_state::gov5_qmdb_genesis_tree(&spec.genesis)
        .map_err(|e| format!("qmdb: {e}"))?;
    let directory = tempfile::tempdir().map_err(|e| e.to_string())?;
    // The QMDB store starts at the parent: its state is the genesis alloc.
    let store = Arc::new(
        Gov5QmdbStateRootStore::persistent(
            parent_hash,
            B256::from(tree.root()),
            tree.snapshot(),
            100,
            directory.path().join("state.bin"),
        )
        .map_err(|e| format!("store: {e}"))?,
    );

    // The block, as the import path receives it.
    let wire = wire_block(vector, &transactions(file, vector));
    let decoded = n42_network::decode_profile1_block_rlp(&wire)
        .map_err(|error| format!("wire decode: {error}"))?;
    let header_rlp = hex_bytes(&vector["header"]["rlp"]);
    assert_eq!(
        n42_consensus::remember_gov5_native_header(&header_rlp),
        decoded.block_hash
    );
    // What every orchestrator intake path does before the engine: the
    // block is the one the QC / proposal names (consensus_loop.rs, the
    // committed hash; execution_bridge.rs, the payload hash), and its header
    // passes the import gate (all but the zero seal).
    if decoded.block_hash != hex_b256(&vector["votedBlockHash"]) {
        return Err(format!(
            "hash binding: block {} is not the named block {}",
            decoded.block_hash, vector["votedBlockHash"]
        ));
    }
    match gate_verdict(file, vector) {
        Err(refusal) if !refusal.contains("Seal") => return Err(format!("import gate: {refusal}")),
        _ => {}
    }
    // committee_evidence, emulated: the vectors' committee link is a label,
    // so the pool (which `committee_evidence_with_the_node_pool` runs) is
    // replaced by the vector's parent link unless `P1_IMPORT_POOL` is set.
    if std::env::var("P1_IMPORT_POOL").is_err()
        && decoded.header.parent_beacon_block_root != Some(hex_b256(&p["committeeLink"]))
    {
        return Err(
            "committee evidence (emulated): parentBeaconBlockRoot is not the parent's link".into(),
        );
    }
    let payload = n42_consensus_service::replay_import::build_gov5_gossip_execution_data(&decoded)
        .map_err(|error| format!("payload: {error}"))?;
    // The reth header gate on the same terms as `gate_verdict`: the vector's
    // proposer is the validator set (B3), and the zero seal is let through
    // by `UnsealedGate` (B2).
    let mut gate_config = config.clone();
    gate_config.validators = vec![n42_chainspec::profile1::Profile1Validator {
        address: decoded.header.beneficiary,
        bls_key: config.validators[0].bls_key.clone(),
    }];

    let block_hash = decoded.block_hash;
    let header_state_root = decoded.header.state_root;
    let output = tokio::task::block_in_place(|| -> Result<_, String> {
        let runtime = reth_tasks::Runtime::test();
        let tree_config = TreeConfig::default();
        let genesis_sealed: SealedHeader<Header> = spec.sealed_genesis_header();
        let mut state = EngineApiTreeState::new(
            10,
            10,
            tree_config.invalid_header_hit_eviction_threshold(),
            genesis_sealed.num_hash(),
            reth_engine_tree::engine::EngineApiKind::Ethereum,
            overlay.clone(),
        );
        let canonical = provider.canonical_in_memory_state();
        // The parent is canonical, its state the genesis's.
        let parent_block = RecoveredBlock::new_sealed(
            SealedBlock::new_unchecked(
                Block {
                    header: parent_header.clone(),
                    body: Default::default(),
                },
                parent_hash,
            ),
            Vec::new(),
        );
        let parent_executed = ExecutedBlock {
            recovered_block: Arc::new(parent_block),
            ..Default::default()
        };
        overlay.insert_block(parent_executed.clone());
        canonical.update_chain(NewCanonicalChain::Commit {
            new: vec![parent_executed],
        });
        canonical.set_canonical_head(SealedHeader::new(parent_header.clone(), parent_hash));

        let mut engine = BasicEngineValidator::new(
            provider.clone(),
            Arc::new({
                let consensus = n42_consensus::N42Consensus::new(spec.clone())
                    .with_header_profile(N42HeaderProfile::Gov5H2)
                    .with_profile1_header_gate(Arc::new(UnsealedGate(Arc::new(
                        n42_consensus_service::profile1_reth_gate::Profile1ConsensusGate::new(
                            &gate_config,
                            &genesis_header,
                        )
                        .expect("gate"),
                    ))));
                // `P1_IMPORT_POOL`: the committee pool the node attaches
                // (components.rs `build_consensus`), from the genesis.
                if std::env::var("P1_IMPORT_POOL").is_ok() {
                    let config = n42_consensus::CommitteePoolConfig::from_genesis(&spec.genesis)
                        .expect("pool config")
                        .expect("a Profile-1 genesis has a committee pool");
                    consensus.with_committee_pool(
                        n42_consensus::shared_committee_pool(&config).expect("pool"),
                    )
                } else {
                    consensus
                }
            }),
            N42EvmConfig::new(spec.clone()),
            N42EngineValidator::new(spec.clone(), N42HeaderProfile::Gov5H2),
            tree_config,
            Box::new(reth_engine_primitives::NoopInvalidBlockHook::default()),
            overlay.clone(),
            runtime,
        )
        .with_state_root_strategy(Arc::new(
            n42_node::qmdb_state_root::Gov5QmdbStateRootStrategy::new(store.clone())
                .with_chain_spec(spec.clone()),
        ));
        engine
            .validate_block_with_state::<N42EngineTypes>(
                BlockOrPayload::Payload(payload),
                TreeCtx::new(&mut state, &canonical),
            )
            .map(|output| output.executed_block.execution_output.clone())
            .map_err(|error| format!("engine: {error:?}"))
    })?;
    let max = U256::MAX;
    let credited = vector["parentState"]
        .as_object()
        .expect("state")
        .iter()
        .filter(|(_, account)| {
            account["balance"]
                .as_str()
                .and_then(|b| b.parse::<U256>().ok())
                == Some(max)
        })
        .map(|(address, _)| {
            let address: alloy_primitives::Address = address.parse().expect("address");
            let balance = output
                .state
                .state
                .get(&address)
                .and_then(|account| account.info.as_ref())
                .map(|info| info.balance);
            (address, balance)
        })
        .collect();
    Ok(Imported {
        block_hash,
        header_state_root,
        credited,
        qmdb_root: store
            .root_for(block_hash)
            .map_err(|e| format!("store: {e}"))?,
        parent_qmdb_root: B256::from(tree.root()),
        fresh_forest_root: B256::from(
            n42_node::qmdb_state::gov5_qmdb_genesis_tree(&post_state_genesis(
                &spec.genesis,
                &output.state,
            ))
            .map_err(|e| format!("qmdb: {e}"))?
            .root(),
        ),
        executed_state_root: n42_consensus::executed_fields(&block_hash)
            .map(|fields| fields.state_root),
    })
}

/// One vector in this process (`P1_IMPORT_ONLY`): prints its verdict as a
/// `P1_IMPORT_RESULT` JSON line. The executed-fields registry and the
/// installed configuration are process-wide, and several vectors share a
/// block hash over different parent states, so each vector runs alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_vector_through_the_import() {
    let Ok(only) = std::env::var("P1_IMPORT_ONLY") else {
        return;
    };
    let file = vectors();
    let vector = file["vectors"]
        .as_array()
        .expect("vectors")
        .iter()
        .find(|vector| vector["name"] == only.as_str())
        .unwrap_or_else(|| panic!("no vector {only}"));
    // Round 4's open vectors and round 5's saturation vectors report the
    // post state.
    let post_state =
        vector["import"]["result"] == "open" || !vector["expectedPostStateRoot"].is_null();
    let verdict = match import(&file, vector) {
        Ok(imported) if post_state => serde_json::json!({
            "result": "accept",
            "blockHash": imported.block_hash,
            "headerStateRoot": imported.header_state_root,
            "qmdbStateRoot": imported.qmdb_root,
            "parentQmdbStateRoot": imported.parent_qmdb_root,
            "freshForestPostStateRoot": imported.fresh_forest_root,
            "executedStateRoot": imported.executed_state_root,
            "credited": imported
                .credited
                .iter()
                .map(|(address, balance)| serde_json::json!({
                    "address": address,
                    "inExecutionOutput": balance.is_some(),
                    "postBalance": balance.unwrap_or(U256::MAX),
                }))
                .collect::<Vec<_>>(),
        }),
        Ok(_) => serde_json::json!({ "result": "accept" }),
        Err(error) => serde_json::json!({
            "result": "refuse",
            "error": error.chars().take(400).collect::<String>(),
        }),
    };
    println!(
        "P1_IMPORT_RESULT {}",
        serde_json::json!({ "name": only, "import": verdict })
    );
}

/// `name` through the import in a child process (with `env` set).
fn import_in_child(exe: &std::path::Path, name: &str, env: &[(&str, &str)]) -> Value {
    let output = std::process::Command::new(exe)
        .args([
            "--exact",
            "one_vector_through_the_import",
            "--nocapture",
            "--test-threads",
            "1",
        ])
        .env("P1_IMPORT_ONLY", name)
        .envs(env.iter().copied())
        .output()
        .expect("run one vector");
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .find_map(|line| line.split_once("P1_IMPORT_RESULT ").map(|(_, result)| result))
        .map(|line| serde_json::from_str::<Value>(line).expect("result")["import"].clone())
        .unwrap_or_else(|| {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let tail: String = stderr.chars().rev().take(400).collect::<Vec<_>>().into_iter().rev().collect();
            // Neither accept nor refuse: agrees with no vector.
            serde_json::json!({ "result": "panic", "error": format!("the import panicked: {tail}") })
        })
}

/// B15 at import: the gov5 wire length (`blockBytes`) against the vector's
/// `maxBlockBytes`: one byte over is refused, the block at the cap imports.
#[test]
fn block_size_at_import_is_the_wire_length() {
    if std::env::var("P1_IMPORT_ONLY").is_ok() {
        return;
    }
    let exe = std::env::current_exe().expect("this test binary");
    let over = import_in_child(&exe, "refuse_block_size_one_over", &[]);
    let at_cap = import_in_child(&exe, "accept_block_size_at_cap", &[]);
    println!("refuse_block_size_one_over: {over}\naccept_block_size_at_cap: {at_cap}");
    assert_eq!(over["result"], "refuse", "{over}");
    assert!(
        over["error"]
            .as_str()
            .is_some_and(|error| error.contains("BlockTooLarge")),
        "{over}"
    );
    assert_eq!(at_cap["result"], "accept", "{at_cap}");
}

/// `committee_evidence` with the committee pool the node builds from the
/// genesis (`components.rs`): the vector's link is refused by
/// `N42Consensus::validate_header_against_parent` (`verify_parent_link`).
/// The vectors' links are synthetic labels, so with the pool attached an
/// accept vector is refused the same way (the pool decides, not the label).
#[test]
fn committee_evidence_with_the_node_pool() {
    if std::env::var("P1_IMPORT_ONLY").is_ok() {
        return;
    }
    let exe = std::env::current_exe().expect("this test binary");
    for name in ["refuse_committee_evidence", "accept_binding_consistent"] {
        let verdict = import_in_child(&exe, name, &[("P1_IMPORT_POOL", "1")]);
        println!("POOL {name}: {verdict}");
        assert_eq!(verdict["result"], "refuse", "{verdict}");
        assert!(
            verdict["error"]
                .as_str()
                .is_some_and(|error| error.contains("Consensus(Other(Mismatch {")),
            "{verdict}"
        );
    }
}

/// The vector's header through the real import gate
/// (`Profile1ImportGate::admit_block` -> `validate_profile1_header`, which
/// every orchestrator and observer intake path runs before the engine),
/// seeded with the vector's parent as a Profile-1 header. The gate's
/// validator set is the vector's proposer alone (so B3's proposer check
/// passes), and the header is re-pointed at that parent (its `parentHash`
/// only). The seal is checked last; the vectors' seal is zero.
fn gate_verdict(file: &Value, vector: &Value) -> Result<(), String> {
    let (_, mut config, genesis_header) =
        n42_chainspec::profile1::profile1_chain_spec(&genesis(file, vector)).expect("genesis");
    let mut header = Profile1Header::decode(&hex_bytes(&vector["header"]["rlp"]))
        .map_err(|error| format!("the header does not decode as Profile 1: {error}"))?;
    config.validators = vec![n42_chainspec::profile1::Profile1Validator {
        address: header.header.beneficiary,
        bls_key: config.validators[0].bls_key.clone(),
    }];
    let p = &vector["parent"];
    let parent = Profile1Header {
        header: Header {
            parent_hash: genesis_header.hash(),
            ommers_hash: B256::ZERO,
            beneficiary: header.header.beneficiary,
            number: quantity(&p["number"]),
            timestamp: quantity(&p["timestamp"]),
            gas_limit: quantity(&p["gasLimit"]),
            gas_used: quantity(&p["gasUsed"]),
            base_fee_per_gas: Some(quantity(&p["baseFeePerGas"])),
            withdrawals_root: genesis_header.header.withdrawals_root,
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(B256::ZERO),
            requests_hash: genesis_header.header.requests_hash,
            slot_number: Some(quantity(&p["number"])),
            extra_data: n42_chainspec::profile1::profile1_extra(1, &[]),
            ..Default::default()
        },
        mobile_registry_root: B256::ZERO,
    };
    let mut gate =
        n42_consensus_service::profile1_header::Profile1ImportGate::new(&config, parent.clone())
            .expect("gate");
    header.header.parent_hash = parent.hash();
    let block = n42_network::Gov5GossipBlock {
        block_hash: header.hash(),
        header: header.header.clone(),
        transactions: Vec::new(),
        rewards: Vec::new(),
        mobile_registry_root: Some(header.mobile_registry_root),
    };
    gate.admit_block(&block)
        .map(|_| ())
        .map_err(|refusal| format!("{refusal:?}"))
}

/// The four header vectors through the real import gate
/// (`Profile1ImportGate::admit_block` -> `validate_profile1_header`), seeded
/// with the vector's parent as a Profile-1 header. The gate's validator set
/// is the vector's proposer alone (so B3's proposer check passes), and the
/// header is re-pointed at that parent (its `parentHash` only: the rules
/// tested read the timestamp, the gas limit and the extra data). The seal is
/// checked last, so a refusal before it is the rule's.
#[test]
fn header_vectors_through_the_import_gate() {
    if std::env::var("P1_IMPORT_ONLY").is_ok() {
        return;
    }
    let file = vectors();
    for name in [
        "refuse_header_form_gas_limit",
        "refuse_header_form_legacy_extra",
        "refuse_header_link_timestamp_same_slot",
        "refuse_header_link_timestamp_off_grid",
        "accept_binding_consistent",
    ] {
        let vector = file["vectors"]
            .as_array()
            .expect("vectors")
            .iter()
            .find(|vector| vector["name"] == name)
            .expect(name);
        let verdict = gate_verdict(&file, vector);
        println!("GATE {name}: {verdict:?}");
        let refusal = format!("{verdict:?}");
        assert!(verdict.is_err());
        if name.starts_with("refuse_") {
            assert!(
                !refusal.contains("Seal"),
                "{name}: refused before the seal: {refusal}"
            );
        } else {
            assert!(
                refusal.contains("Seal"),
                "{name}: only the zero seal: {refusal}"
            );
        }
    }
}

/// Whether an imported saturation vector's post state is the vector's: the
/// fresh-forest root is `expectedPostStateRoot` and every credited account
/// holds 2^256 - 1 (draft section 2.2). `None` for a vector without an
/// `expectedPostStateRoot`.
fn post_state_agrees(vector: &Value, import: &Value) -> Option<bool> {
    let expected = vector["expectedPostStateRoot"].as_str()?;
    let max = format!("{:#x}", U256::MAX);
    let credited = import["credited"].as_array().cloned().unwrap_or_default();
    Some(
        import["result"] == "accept"
            && import["freshForestPostStateRoot"].as_str() == Some(expected)
            && !credited.is_empty()
            && credited
                .iter()
                .all(|account| account["postBalance"].as_str() == Some(max.as_str())),
    )
}

/// The vectors carrying `expectedPostStateRoot` (r5: the two balance
/// saturation vectors) through the import, each in its own process: the
/// block imports, the credited balance stays at 2^256 - 1 and the
/// fresh-forest root of the post-state is the vector's.
#[test]
fn saturation_vectors_post_state_root() {
    if std::env::var("P1_IMPORT_ONLY").is_ok() {
        return;
    }
    let file = vectors();
    let exe = std::env::current_exe().expect("this test binary");
    let saturation: Vec<&Value> = file["vectors"]
        .as_array()
        .expect("vectors")
        .iter()
        .filter(|vector| !vector["expectedPostStateRoot"].is_null())
        .collect();
    if file["schema"] == "n42-p1-includability-vectors-5" {
        assert_eq!(saturation.len(), 2);
    }
    for vector in saturation {
        let name = vector["name"].as_str().expect("name");
        let import = import_in_child(&exe, name, &[]);
        println!("SATURATION {name}: {import}");
        assert_eq!(import["result"], "accept", "{name}: {import}");
        assert_eq!(
            import["freshForestPostStateRoot"], vector["expectedPostStateRoot"],
            "{name}: the post-state root"
        );
        assert_eq!(
            post_state_agrees(vector, &import),
            Some(true),
            "{name}: {import}"
        );
    }
}

/// Every vector through the import, each in its own process: its import
/// outcome is the vector's `import.result` (schema 4; the vote
/// `expected.result` for an older file), and a saturation vector's post
/// state is the vector's. Open vectors (r4) are reported; r5 has none.
/// Writes the per-vector results to `P1_IMPORT_OUT` (when set).
#[test]
fn all_vectors_through_the_import() {
    if std::env::var("P1_IMPORT_ONLY").is_ok() {
        return;
    }
    let file = vectors();
    let exe = std::env::current_exe().expect("this test binary");
    let mut results = Vec::new();
    let (mut refused_accepts, mut accepted_refuses) = (Vec::new(), Vec::new());
    let (mut agree, mut open, mut post_state_differs) = (0, Vec::new(), Vec::new());
    let mut panicked = Vec::new();
    for vector in file["vectors"].as_array().expect("vectors") {
        let name = vector["name"].as_str().expect("name");
        let import = import_in_child(&exe, name, &[]);
        let expected = vector["expected"]["result"].as_str().expect("result");
        let expected_import = vector["import"]["result"].as_str().unwrap_or(expected);
        let got = import["result"].as_str().expect("result").to_string();
        println!("{name}: expected import {expected_import} (vote {expected}), import {got}");
        match (expected_import, got.as_str()) {
            (_, "panic") => panicked.push(name.to_string()),
            ("accept", "refuse") => refused_accepts.push(name.to_string()),
            ("refuse", "accept") => accepted_refuses.push(name.to_string()),
            ("open", _) => {
                println!("OPEN {name}: {import}");
                open.push(name.to_string());
            }
            _ if post_state_agrees(vector, &import) == Some(false) => {
                println!("POST STATE DIFFERS {name}: {import}");
                post_state_differs.push(name.to_string());
            }
            ("accept", "accept") | ("refuse", "refuse") => agree += 1,
            other => panic!("{name}: outcomes {other:?}"),
        }
        let expected_set = match &vector["expected"]["check"] {
            Value::String(id) => vec![Value::from(id.clone())],
            Value::Array(ids) => ids.clone(),
            _ => Vec::new(),
        };
        results.push(serde_json::json!({
            "name": name,
            "expected": { "result": expected },
            "expectedSet": expected_set,
            "expectedImport": { "result": expected_import },
            "expectedPostStateRoot": vector["expectedPostStateRoot"],
            "postStateAgrees": post_state_agrees(vector, &import),
            "n42Import": import,
        }));
    }
    println!(
        "import: {agree} agree, {} differ, {} open",
        accepted_refuses.len() + refused_accepts.len() + post_state_differs.len() + panicked.len(),
        open.len()
    );
    println!("POST STATE DIFFERS on these vectors: {post_state_differs:?}");
    println!("IMPORT ACCEPTS these refuse vectors: {accepted_refuses:?}");
    println!("IMPORT REFUSES these accept vectors: {refused_accepts:?}");
    println!("IMPORT PANICS on these vectors: {panicked:?}");
    if let Ok(out) = std::env::var("P1_IMPORT_OUT") {
        let raw = std::fs::read(vectors_path()).expect("the vector file");
        let sha = {
            use sha2::Digest as _;
            alloy_primitives::hex::encode(sha2::Sha256::digest(&raw))
        };
        let report = serde_json::json!({
            "schema": "n42-26-p1-includability-import-results-3",
            "vectorsFile": vectors_path().file_name().expect("file").to_string_lossy(),
            "vectorsSha256": sha,
            "vectorsSchema": file["schema"],
            "count": results.len(),
            "agree": agree,
            "importAcceptsRefuseVectors": accepted_refuses,
            "importRefusesAcceptVectors": refused_accepts,
            "importPanics": panicked,
            "postStateDiffers": post_state_differs,
            "open": open,
            "client": std::env::var("P1_IMPORT_CLIENT").unwrap_or_else(|_| "n42-26".into()),
            "vectors": results,
        });
        std::fs::write(
            out,
            serde_json::to_string_pretty(&report).expect("json") + "\n",
        )
        .expect("write the results");
    }
    let none: [String; 0] = [];
    assert_eq!(accepted_refuses, none, "the import accepts these");
    assert_eq!(refused_accepts, none, "the import refuses these");
    assert_eq!(post_state_differs, none, "another post state");
    assert_eq!(panicked, none, "the import panicked");
    assert_eq!(agree + open.len(), results.len());
    if file["schema"] == "n42-p1-includability-vectors-5" {
        assert_eq!((agree, open.len()), (171, 0), "every r5 vector");
    }
}
