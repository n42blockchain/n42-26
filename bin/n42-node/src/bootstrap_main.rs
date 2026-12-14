use alloy_primitives::{B256, keccak256};
use clap::Parser;
use n42_chainspec::ConsensusConfig;
use n42_consensus::{
    ValidatorSet,
    protocol::quorum::{
        ConsensusSigningProfile, verify_commit_qc_with_profile, verify_qc_any_domain_with_profile,
    },
};
use n42_consensus_service::{
    bootstrap::{BOOTSTRAP_BUNDLE_VERSION, Gov5BootstrapBundle, Gov5BootstrapPayload},
    persistence::{ConsensusSnapshot, load_consensus_state, save_consensus_state},
};
use n42_network::{
    h2_wire::decode_h2_qc, quorum_certificate_from_h2, verify_finalized_range_stream,
};
use n42_primitives::consensus::H2V4ChainIdentity;
use n42_twig_core::qmdb_compat::verify_portable_stream;
use std::{
    fs::OpenOptions,
    io::{BufReader, Cursor, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Parser)]
#[command(
    name = "n42-bootstrap",
    about = "Build a self-contained authenticated Gov5 participant bootstrap bundle"
)]
struct Args {
    #[arg(long)]
    consensus_config: PathBuf,
    /// Native Rust consensus snapshot. Mutually exclusive with
    /// --gov5-hotstuff-state-hex.
    #[arg(long, conflicts_with = "gov5_hotstuff_state_hex")]
    consensus_state: Option<PathBuf>,
    /// Hex value stored at Gov5 HotStuffState["state"]:
    /// v1 view/timeouts/QCs or N42HSSv2 with durable R1/R2 vote watermarks.
    #[arg(long, conflicts_with = "consensus_state")]
    gov5_hotstuff_state_hex: Option<String>,
    #[arg(long, required_unless_present = "consensus_state_out")]
    genesis_range: Option<PathBuf>,
    #[arg(long, required_unless_present = "consensus_state_out")]
    finalized_range: Option<PathBuf>,
    #[arg(long, required_unless_present = "consensus_state_out")]
    qmdb_checkpoint: Option<PathBuf>,
    #[arg(long)]
    chain_id: u64,
    #[arg(long)]
    genesis_hash: B256,
    #[arg(long, required_unless_present = "consensus_state_out")]
    sequence: Option<u64>,
    #[arg(long, required_unless_present = "consensus_state_out")]
    output: Option<PathBuf>,
    /// Checkpoint-anchored mode: write only `consensus_state.json` for a
    /// member whose execution layer was initialised at the checkpoint by
    /// `n42-init-snapshot` (a chain whose history cannot be re-executed).
    /// Requires `--gov5-hotstuff-state-hex`, `--genesis`, `--checkpoint-block`
    /// and `--checkpoint-hash`; the commit QC is verified against the
    /// validator set and must name the checkpoint block.
    ///
    /// Not for Profile-1 chains: a Profile-1 genesis is refused (a Profile-1
    /// member starts at a checkpoint only from a CP1 bundle through
    /// `n42-init-snapshot --bundle`). Unsupported as well, and refused before
    /// anything is written: gov5 state whose locked QC is below its Round-2
    /// (CommitVote) watermark, which is always so for v1 state (no vote
    /// clocks; the watermark is closed at the current view). The node's
    /// lock/journal guard refuses to start from such state; rebuild the
    /// member by sync from a peer instead.
    #[arg(long, requires_all = ["gov5_hotstuff_state_hex", "genesis"])]
    consensus_state_out: Option<PathBuf>,
    /// The chain's genesis file (checkpoint-anchored mode): its chain id must
    /// equal `--chain-id`, and a Profile-1 genesis is refused.
    #[arg(long, requires = "consensus_state_out")]
    genesis: Option<PathBuf>,
    #[arg(long, requires = "consensus_state_out")]
    checkpoint_block: Option<u64>,
    #[arg(long, requires = "consensus_state_out")]
    checkpoint_hash: Option<B256>,
    /// Verify gov5's QCs with the pre-interopV4 signing domains.
    #[arg(long, requires = "consensus_state_out")]
    legacy_signing: bool,
}

fn read_u32_le(bytes: &[u8], offset: usize, label: &str) -> eyre::Result<u32> {
    let value = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| eyre::eyre!("Gov5 HotStuff state is truncated before {label}"))?;
    Ok(u32::from_le_bytes(value.try_into().expect("fixed width")))
}

fn read_u64_le(bytes: &[u8], offset: usize, label: &str) -> eyre::Result<u64> {
    let value = bytes
        .get(offset..offset + 8)
        .ok_or_else(|| eyre::eyre!("Gov5 HotStuff state is truncated before {label}"))?;
    Ok(u64::from_le_bytes(value.try_into().expect("fixed width")))
}

fn snapshot_from_gov5_state(
    encoded_hex: &str,
    committed_block_count: u64,
    validators: &[n42_chainspec::ValidatorInfo],
    fault_tolerance: u32,
) -> eyre::Result<ConsensusSnapshot> {
    let encoded_hex = encoded_hex.strip_prefix("0x").unwrap_or(encoded_hex);
    let bytes =
        hex::decode(encoded_hex).map_err(|error| eyre::eyre!("invalid Gov5 state hex: {error}"))?;
    let is_v2 = bytes.starts_with(b"N42HSSv2");
    let header = if is_v2 { 100 } else { 12 };
    let view_offset = if is_v2 { 8 } else { 0 };
    let current_view = read_u64_le(&bytes, view_offset, "view")?;
    let consecutive_timeouts = read_u32_le(&bytes, view_offset + 8, "consecutive timeout count")?;
    let locked_len = usize::try_from(read_u32_le(&bytes, header, "locked QC length")?)?;
    let locked_start = header + 4;
    let locked_end = locked_start
        .checked_add(locked_len)
        .ok_or_else(|| eyre::eyre!("Gov5 locked QC length overflows"))?;
    let locked_bytes = bytes
        .get(locked_start..locked_end)
        .ok_or_else(|| eyre::eyre!("Gov5 HotStuff state has a truncated locked QC"))?;
    let committed_bytes = if is_v2 {
        let committed_len =
            usize::try_from(read_u32_le(&bytes, locked_end, "committed QC length")?)?;
        let start = locked_end
            .checked_add(4)
            .ok_or_else(|| eyre::eyre!("Gov5 QC offset overflows"))?;
        let end = start
            .checked_add(committed_len)
            .ok_or_else(|| eyre::eyre!("Gov5 committed QC length overflows"))?;
        if end != bytes.len() {
            return Err(eyre::eyre!(
                "Gov5 v2 state is truncated or has trailing bytes"
            ));
        }
        bytes.get(start..end).filter(|data| !data.is_empty())
    } else {
        bytes.get(locked_end..).filter(|data| !data.is_empty())
    }
    .ok_or_else(|| eyre::eyre!("Gov5 HotStuff state has no committed QC"))?;
    // v1 has no durable vote clocks; close its recovered current view rather
    // than assuming the validator never voted after the last commit.
    let last_voted_view = if is_v2 {
        read_u64_le(&bytes, 20, "last voted view")?
    } else {
        current_view
    };
    let last_commit_voted_view = if is_v2 {
        read_u64_le(&bytes, 60, "last commit voted view")?
    } else {
        current_view
    };
    let locked_qc = quorum_certificate_from_h2(
        decode_h2_qc(locked_bytes)
            .map_err(|error| eyre::eyre!("invalid Gov5 locked QC: {error}"))?,
    )
    .map_err(|error| eyre::eyre!("invalid Gov5 locked QC: {error}"))?;
    let last_committed_qc = quorum_certificate_from_h2(
        decode_h2_qc(committed_bytes)
            .map_err(|error| eyre::eyre!("invalid Gov5 committed QC: {error}"))?,
    )
    .map_err(|error| eyre::eyre!("invalid Gov5 committed QC: {error}"))?;
    if current_view <= last_committed_qc.view {
        return Err(eyre::eyre!(
            "Gov5 current view {current_view} does not follow committed QC view {}",
            last_committed_qc.view
        ));
    }
    Ok(ConsensusSnapshot {
        version: 5,
        current_view,
        locked_qc,
        last_committed_qc: last_committed_qc.clone(),
        consecutive_timeouts,
        timeout_count_view: 0,
        scheduled_epoch_transition: None,
        authorized_verifiers: Vec::new(),
        committed_block_count,
        // Preserve both durable vote watermarks across cross-client recovery.
        last_voted_view: last_voted_view.max(last_committed_qc.view),
        last_commit_voted_view: last_commit_voted_view.max(last_committed_qc.view),
        current_epoch_validators: Some((0, validators.to_vec(), fault_tolerance)),
        execution_validated_head_view: last_committed_qc.view,
        execution_validated_head_hash: last_committed_qc.block_hash,
    })
}

fn read(path: &Path) -> eyre::Result<Vec<u8>> {
    std::fs::read(path).map_err(|error| eyre::eyre!("failed to read {}: {error}", path.display()))
}

fn atomic_write(path: &Path, bytes: &[u8]) -> eyre::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

/// Checkpoint-anchored mode is for gov5 chains only: a Profile-1 genesis is
/// refused, and the genesis must be the chain `--chain-id` names.
fn refuse_profile1_genesis(raw: &serde_json::Value, chain_id: u64) -> eyre::Result<()> {
    if n42_chainspec::profile1::raw_genesis_declares_profile(raw) {
        return Err(eyre::eyre!(
            "the genesis declares a Profile-1 chain; --consensus-state-out does not serve Profile-1 \
             chains: a Profile-1 member starts at a checkpoint only from a CP1 bundle \
             (n42-init-snapshot --bundle), or is rebuilt by sync from a peer"
        ));
    }
    let genesis_chain_id = raw
        .get("config")
        .and_then(|config| config.get("chainId"))
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| eyre::eyre!("the genesis has no config.chainId"))?;
    if genesis_chain_id != chain_id {
        return Err(eyre::eyre!(
            "the genesis is chain {genesis_chain_id}, --chain-id is {chain_id}"
        ));
    }
    Ok(())
}

/// The node's lock/journal guard (`persistence::restart_lock`) refuses a start
/// whose lock is below the Round-2 watermark; such state is refused here,
/// before anything is written.
fn refuse_lock_below_commit_watermark(snapshot: &ConsensusSnapshot) -> eyre::Result<()> {
    if snapshot.locked_qc.view < snapshot.last_commit_voted_view {
        return Err(eyre::eyre!(
            "gov5 state has its locked QC at view {} below its Round-2 (CommitVote) watermark {} \
             (always so for v1 state, which has no vote clocks); the node's lock/journal guard \
             refuses to start from it. Unsupported: rebuild this member by sync from a peer",
            snapshot.locked_qc.view,
            snapshot.last_commit_voted_view
        ));
    }
    Ok(())
}

fn write_checkpoint_consensus_state(args: &Args, config: &ConsensusConfig) -> eyre::Result<()> {
    let out = args
        .consensus_state_out
        .as_ref()
        .expect("checkpoint mode is selected by this argument");
    let genesis_path = args
        .genesis
        .as_ref()
        .ok_or_else(|| eyre::eyre!("--consensus-state-out requires --genesis"))?;
    let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(genesis_path)?)
        .map_err(|error| eyre::eyre!("genesis {}: {error}", genesis_path.display()))?;
    refuse_profile1_genesis(&raw, args.chain_id)?;
    let state_hex = args
        .gov5_hotstuff_state_hex
        .as_ref()
        .ok_or_else(|| eyre::eyre!("--consensus-state-out requires --gov5-hotstuff-state-hex"))?;
    let checkpoint_block = args
        .checkpoint_block
        .ok_or_else(|| eyre::eyre!("--consensus-state-out requires --checkpoint-block"))?;
    let checkpoint_hash = args
        .checkpoint_hash
        .ok_or_else(|| eyre::eyre!("--consensus-state-out requires --checkpoint-hash"))?;
    let snapshot = snapshot_from_gov5_state(
        state_hex,
        checkpoint_block,
        &config.initial_validators,
        config.fault_tolerance,
    )?;
    if snapshot.last_committed_qc.block_hash != checkpoint_hash {
        return Err(eyre::eyre!(
            "gov5 committed QC names block {}, but the checkpoint is {checkpoint_hash}",
            snapshot.last_committed_qc.block_hash
        ));
    }
    let validator_set = ValidatorSet::try_new(&config.initial_validators, config.fault_tolerance)
        .map_err(|error| eyre::eyre!("invalid validator set: {error}"))?;
    let profile = if args.legacy_signing {
        ConsensusSigningProfile::Gov5Legacy
    } else {
        ConsensusSigningProfile::H2V4(H2V4ChainIdentity {
            chain_id: args.chain_id,
            genesis_hash: args.genesis_hash,
        })
    };
    verify_commit_qc_with_profile(
        &snapshot.last_committed_qc,
        &validator_set,
        &B256::ZERO,
        profile,
    )
    .map_err(|error| eyre::eyre!("gov5 committed QC failed verification: {error}"))?;
    if snapshot.locked_qc != snapshot.last_committed_qc {
        verify_qc_any_domain_with_profile(
            &snapshot.locked_qc,
            &validator_set,
            &B256::ZERO,
            profile,
        )
        .map_err(|error| eyre::eyre!("gov5 locked QC failed verification: {error}"))?;
    }
    snapshot
        .validate()
        .map_err(|error| eyre::eyre!("consensus snapshot is inconsistent: {error}"))?;
    refuse_lock_below_commit_watermark(&snapshot)?;
    save_consensus_state(out, &snapshot)?;
    println!(
        "wrote {} view={} locked_qc_view={} committed_qc_view={} committed_block={} {}",
        out.display(),
        snapshot.current_view,
        snapshot.locked_qc.view,
        snapshot.last_committed_qc.view,
        checkpoint_block,
        checkpoint_hash
    );
    Ok(())
}

fn main() -> eyre::Result<()> {
    let args = Args::parse();
    let config = ConsensusConfig::from_file(&args.consensus_config)
        .map_err(|error| eyre::eyre!("invalid consensus config: {error}"))?;
    if config.initial_validators.is_empty() {
        return Err(eyre::eyre!(
            "bootstrap creation requires an explicit validator set"
        ));
    }
    if args.consensus_state_out.is_some() {
        return write_checkpoint_consensus_state(&args, &config);
    }
    let sequence = args
        .sequence
        .ok_or_else(|| eyre::eyre!("--sequence is required"))?;
    if sequence == 0 {
        return Err(eyre::eyre!("--sequence must be greater than zero"));
    }
    let output = args
        .output
        .clone()
        .ok_or_else(|| eyre::eyre!("--output is required"))?;
    let genesis_range = read(
        args.genesis_range
            .as_deref()
            .ok_or_else(|| eyre::eyre!("--genesis-range is required"))?,
    )?;
    let finalized_range = read(
        args.finalized_range
            .as_deref()
            .ok_or_else(|| eyre::eyre!("--finalized-range is required"))?,
    )?;
    let qmdb_checkpoint = read(
        args.qmdb_checkpoint
            .as_deref()
            .ok_or_else(|| eyre::eyre!("--qmdb-checkpoint is required"))?,
    )?;

    let qmdb = verify_portable_stream(
        Cursor::new(&qmdb_checkpoint),
        args.chain_id,
        &args.genesis_hash.into(),
    )
    .map_err(|error| eyre::eyre!("QMDB checkpoint authentication failed: {error}"))?;
    let range = verify_finalized_range_stream(
        BufReader::new(Cursor::new(&finalized_range)),
        args.chain_id,
        args.genesis_hash,
    )
    .map_err(|error| eyre::eyre!("finalized range authentication failed: {error}"))?;
    let genesis = verify_finalized_range_stream(
        BufReader::new(Cursor::new(&genesis_range)),
        args.chain_id,
        args.genesis_hash,
    )
    .map_err(|error| eyre::eyre!("genesis range authentication failed: {error}"))?;
    if genesis.from_block != 0 || genesis.to_block != 0 {
        return Err(eyre::eyre!(
            "genesis range must contain exactly authenticated block zero"
        ));
    }
    if range.from_block != 1
        || range.to_block != qmdb.block_number
        || range.last_block_hash != B256::from(qmdb.block_hash)
        || range.last_state_root != B256::from(qmdb.root)
    {
        return Err(eyre::eyre!(
            "finalized range and QMDB checkpoint do not identify the same execution head"
        ));
    }
    let snapshot = if let Some(path) = &args.consensus_state {
        load_consensus_state(path)?
            .ok_or_else(|| eyre::eyre!("consensus snapshot does not exist"))?
    } else if let Some(state) = &args.gov5_hotstuff_state_hex {
        snapshot_from_gov5_state(
            state,
            qmdb.block_number,
            &config.initial_validators,
            config.fault_tolerance,
        )?
    } else {
        return Err(eyre::eyre!(
            "one of --consensus-state or --gov5-hotstuff-state-hex is required"
        ));
    };
    if snapshot.committed_block_count != qmdb.block_number
        || snapshot.last_committed_qc.block_hash != B256::from(qmdb.block_hash)
        || snapshot.execution_validated_head_hash != B256::from(qmdb.block_hash)
        || snapshot.execution_validated_head_view != snapshot.last_committed_qc.view
    {
        return Err(eyre::eyre!(
            "consensus snapshot, execution-validity guard, and QMDB checkpoint are mixed or regressing"
        ));
    }

    let issued_at_unix_secs = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let replay_nonce = keccak256(
        [
            args.chain_id.to_le_bytes().as_slice(),
            sequence.to_le_bytes().as_slice(),
            issued_at_unix_secs.to_le_bytes().as_slice(),
            args.genesis_hash.as_slice(),
            output.as_os_str().as_encoded_bytes(),
        ]
        .concat(),
    );
    let payload = Gov5BootstrapPayload {
        format_version: BOOTSTRAP_BUNDLE_VERSION,
        sequence,
        replay_nonce,
        issued_at_unix_secs,
        chain_id: args.chain_id,
        genesis_hash: args.genesis_hash,
        checkpoint_block: qmdb.block_number,
        checkpoint_block_hash: B256::from(qmdb.block_hash),
        checkpoint_qmdb_root: B256::from(qmdb.root),
        commit_qc: snapshot.last_committed_qc,
        locked_qc: snapshot.locked_qc,
        next_view: snapshot.current_view,
        validators: config.initial_validators.clone(),
        fault_tolerance: config.fault_tolerance,
        last_execution_validated_view: snapshot.execution_validated_head_view,
        genesis_range,
        finalized_range,
        qmdb_checkpoint,
    };
    let bundle = Gov5BootstrapBundle::seal(payload)?;
    bundle.verify(
        H2V4ChainIdentity {
            chain_id: args.chain_id,
            genesis_hash: args.genesis_hash,
        },
        &config.initial_validators,
        config.fault_tolerance,
    )?;
    atomic_write(&output, &serde_json::to_vec_pretty(&bundle)?)?;
    println!(
        "wrote {} (sequence {}, digest {}, checkpoint {} {})",
        output.display(),
        bundle.payload.sequence,
        bundle.content_digest,
        bundle.payload.checkpoint_block,
        bundle.payload.checkpoint_block_hash
    );
    Ok(())
}

#[cfg(test)]
mod gov5_recovery_tests {
    use super::*;
    fn qc() -> Vec<u8> {
        let key = n42_primitives::BlsSecretKey::from_bytes(&[1; 32]).unwrap();
        let signature = key.sign_h2_v4(b"fixture").to_bytes();
        let mut data = 3u64.to_le_bytes().to_vec();
        for field in [&[7u8; 32][..], &signature[..], &[1u8, 0, 1][..]] {
            data.extend_from_slice(&(field.len() as u32).to_le_bytes());
            data.extend_from_slice(field);
        }
        data
    }
    fn state(v2: bool) -> Vec<u8> {
        let qc = qc();
        let mut data = Vec::new();
        if v2 {
            data.extend_from_slice(b"N42HSSv2");
        }
        data.extend_from_slice(&9u64.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        if v2 {
            data.extend_from_slice(&8u64.to_le_bytes());
            data.extend_from_slice(&[7; 32]);
            data.extend_from_slice(&7u64.to_le_bytes());
            data.extend_from_slice(&[7; 32]);
        }
        data.extend_from_slice(&(qc.len() as u32).to_le_bytes());
        data.extend_from_slice(&qc);
        if v2 {
            data.extend_from_slice(&(qc.len() as u32).to_le_bytes());
        }
        data.extend_from_slice(&qc);
        data
    }
    #[test]
    fn preserves_v2_vote_clocks_above_committed_qc() {
        let snapshot = snapshot_from_gov5_state(&hex::encode(state(true)), 42, &[], 0).unwrap();
        assert_eq!(snapshot.current_view, 9);
        assert_eq!(snapshot.last_committed_qc.view, 3);
        assert_eq!(snapshot.last_voted_view, 8);
        assert_eq!(snapshot.last_commit_voted_view, 7);
    }
    #[test]
    fn v1_closes_the_unknown_outstanding_vote_view() {
        let snapshot = snapshot_from_gov5_state(&hex::encode(state(false)), 42, &[], 0).unwrap();
        assert_eq!(snapshot.last_voted_view, 9);
        assert_eq!(snapshot.last_commit_voted_view, 9);
    }
    #[test]
    fn a_profile1_genesis_or_another_chain_is_refused() {
        let p1 = serde_json::json!({"config": {"chainId": 94, "n42Profile": 1}});
        let error = refuse_profile1_genesis(&p1, 94).unwrap_err().to_string();
        assert!(error.contains("Profile-1"), "{error}");
        let case_variant = serde_json::json!({"Config": {"chainId": 94, "N42PROFILE": 1}});
        assert!(refuse_profile1_genesis(&case_variant, 94).is_err());
        let gov5 = serde_json::json!({"config": {"chainId": 94}});
        refuse_profile1_genesis(&gov5, 94).unwrap();
        assert!(refuse_profile1_genesis(&gov5, 95).is_err());
        assert!(refuse_profile1_genesis(&serde_json::json!({"config": {}}), 94).is_err());
    }
    #[test]
    fn state_the_lock_journal_guard_would_refuse_is_not_written() {
        // v1: no vote clocks, the R2 watermark is closed at the current view (9),
        // above the locked QC.
        let v1 = snapshot_from_gov5_state(&hex::encode(state(false)), 42, &[], 0).unwrap();
        assert!(v1.locked_qc.view < v1.last_commit_voted_view);
        let error = refuse_lock_below_commit_watermark(&v1)
            .unwrap_err()
            .to_string();
        assert!(error.contains("rebuild this member by sync"), "{error}");
        let mut v2 = snapshot_from_gov5_state(&hex::encode(state(true)), 42, &[], 0).unwrap();
        v2.last_commit_voted_view = v2.locked_qc.view;
        refuse_lock_below_commit_watermark(&v2).unwrap();
        v2.last_commit_voted_view += 1;
        assert!(refuse_lock_below_commit_watermark(&v2).is_err());
    }
    #[test]
    fn v2_truncation_and_trailing_data_fail_closed() {
        let data = state(true);
        for len in 0..data.len() {
            assert!(
                snapshot_from_gov5_state(&hex::encode(&data[..len]), 42, &[], 0).is_err(),
                "len={len}"
            );
        }
        let mut trailing = data;
        trailing.push(0);
        assert!(snapshot_from_gov5_state(&hex::encode(trailing), 42, &[], 0).is_err());
    }
}
