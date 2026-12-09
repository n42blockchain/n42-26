//! mxpin2 test-only PrepareQC re-publisher (gate cell tooling, never a node).
//!
//! Two modes, both with a throwaway ed25519 libp2p identity and a Profile-1
//! H2-v4 gossip service (no consensus engine, no keys, no signing):
//!
//! * `capture <chain_id> <genesis_hash> <max_block_bytes> <out_dir> <dial>...`
//!   joins the cell's mesh and writes every public PrepareQC it sees to
//!   `<out_dir>/prepare_qc-<view>.bin` (the encoded gossip bytes, unchanged),
//!   and logs every CommitVote (view, voter, block).
//! * `publish <chain_id> <genesis_hash> <max_block_bytes> <file> <dial>`
//!   dials one node (the restarted member), waits for the mesh, re-publishes
//!   the captured PrepareQC from `<file>` a few times, and logs every Vote and
//!   CommitVote the node sends back (the evidence the gate step checks).
//!
//! It re-publishes ONLY a PrepareQC: any other message kind in `<file>` is
//! refused. A PrepareQC is a public quorum certificate; re-sending it needs
//! no key.

use alloy_primitives::B256;
use n42_network::{
    NetworkEvent, NetworkService, TransportConfig, build_interop_observer_swarm,
    h2_v4::{decode_gossip, encode_gossip},
    h2_wire::H2Message,
};
use n42_primitives::consensus::H2V4ChainIdentity;
use std::{collections::HashMap, path::PathBuf, time::Duration};

fn usage() -> eyre::Report {
    eyre::eyre!(
        "usage: mxpin2_injector capture <chain_id> <genesis_hash> <max_block_bytes> <out_dir> <multiaddr>...\n\
         \x20      mxpin2_injector publish <chain_id> <genesis_hash> <max_block_bytes> <file> <multiaddr>"
    )
}

#[tokio::main]
async fn main() -> eyre::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 6 {
        return Err(usage());
    }
    let mode = args[0].as_str();
    let chain_id: u64 = args[1].parse()?;
    let genesis_hash: B256 = args[2].parse()?;
    let max_block_bytes: u64 = args[3].parse()?;
    let path = PathBuf::from(&args[4]);
    let dials: Vec<libp2p::Multiaddr> = args[5..]
        .iter()
        .map(|addr| addr.parse())
        .collect::<Result<_, _>>()?;
    let identity = H2V4ChainIdentity {
        chain_id,
        genesis_hash,
    };

    let to_publish = match mode {
        "capture" => {
            std::fs::create_dir_all(&path)?;
            None
        }
        "publish" => {
            if dials.len() != 1 {
                return Err(eyre::eyre!("publish dials exactly one node"));
            }
            let bytes = std::fs::read(&path)?;
            let envelope = decode_gossip(&bytes, identity)
                .map_err(|e| eyre::eyre!("captured file does not decode: {e}"))?;
            let H2Message::PrepareQc(ref qc) = envelope.message else {
                return Err(eyre::eyre!("refusing: the file is not a PrepareQC"));
            };
            println!("loaded PrepareQC view={} block={}", qc.view, qc.block_hash);
            Some(envelope)
        }
        _ => return Err(usage()),
    };

    // Throwaway identity, or a fixed test seed (MXPIN2_INJ_KEY = file with 32-byte hex) so
    // the cell's peers file can name the injector; listen port MXPIN2_INJ_PORT (default any).
    let keypair = match std::env::var("MXPIN2_INJ_KEY") {
        Ok(file) => {
            let hex_seed = std::fs::read_to_string(file)?;
            let mut seed = hex::decode(hex_seed.trim().trim_start_matches("0x"))?;
            libp2p::identity::Keypair::ed25519_from_bytes(&mut seed)?
        }
        Err(_) => libp2p::identity::Keypair::generate_ed25519(),
    };
    let listen_port: u16 = match std::env::var("MXPIN2_INJ_PORT") {
        Ok(port) => port.parse()?,
        Err(_) => 0,
    };
    println!("injector peer id {}", keypair.public().to_peer_id());
    let mut transport = TransportConfig::for_network_size(8);
    transport.profile1_max_block_bytes = Some(max_block_bytes);
    transport.enable_mdns = false;
    transport.enable_kademlia = false;
    let swarm = build_interop_observer_swarm(keypair, transport, genesis_hash)?;
    // Participant mode only so the service may publish on the G2 topics;
    // no validator index, no expected peers, no engine behind it.
    let (mut service, handle, mut consensus_events, mut events) =
        NetworkService::new_profile1_participant(
            swarm,
            HashMap::new(),
            false,
            chain_id,
            genesis_hash,
            max_block_bytes,
        )?;
    service.listen_on(format!("/ip4/127.0.0.1/tcp/{listen_port}").parse()?)?;
    service.listen_on(format!("/ip4/127.0.0.1/udp/{listen_port}/quic-v1").parse()?)?;
    for addr in &dials {
        service.dial(addr.clone())?;
    }
    tokio::spawn(service.run());

    if let Some(envelope) = to_publish {
        // Let the connection and the gossipsub mesh form, then publish a few
        // times (a node drops duplicates by message id).
        tokio::time::sleep(Duration::from_secs(5)).await;
        for round in 0..5 {
            handle.broadcast_h2_v4(envelope.clone())?;
            println!("published PrepareQC round {round}");
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    let deadline = tokio::time::sleep(Duration::from_secs(if mode == "capture" {
        3600
    } else {
        60
    }));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            // A participant service routes H2-v4 messages to the consensus lane.
            event = async {
                tokio::select! {
                    e = consensus_events.recv() => e,
                    e = events.recv() => e,
                }
            } => {
                let Some(event) = event else { break };
                let NetworkEvent::H2V4Message { source, envelope } = event else { continue };
                match &envelope.message {
                    H2Message::PrepareQc(qc) if mode == "capture" => {
                        let file = path.join(format!("prepare_qc-{}.bin", qc.view));
                        if !file.exists() {
                            std::fs::write(&file, encode_gossip(&envelope)?)?;
                            println!("captured PrepareQC view={} block={} from {source}", qc.view, qc.block_hash);
                        }
                    }
                    H2Message::CommitVote(vote) => println!(
                        "seen CommitVote view={} voter={} block={} from {source}",
                        vote.view, vote.voter, vote.block_hash
                    ),
                    H2Message::Vote(vote) if mode == "publish" => println!(
                        "seen Vote view={} voter={} block={} from {source}",
                        vote.view, vote.voter, vote.block_hash
                    ),
                    _ => {}
                }
            }
        }
    }
    Ok(())
}
