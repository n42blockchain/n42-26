//! An [`ExecutionLayer`] for a validator key that shares its machine with
//! the key owning the execution layer ("import once per host").
//!
//! One node on the machine (the owner) builds and executes; the other keys
//! of the same operator run with `N42_EL_OWNER_RPC=127.0.0.1:<owner http
//! port>` and do not execute. Such a key reports a block as valid once its
//! body is the one the block's header commits to and the owner's chain holds
//! the block, and never builds: until payload building is
//! routed to the owner, leadership has to stay with the owner's key.
//!
//! Scope: keys of one operator on one machine. A key configured this way
//! adds a signature to the owner's check, not an independent execution.

use super::{BuiltBlock, ElError, ExecutionLayer, OwnerHeader, ResolveKind};
use alloy_primitives::B256;
use alloy_rpc_types_engine::{
    ExecutionData, ForkchoiceState, ForkchoiceUpdated, PayloadAttributes, PayloadId, PayloadStatus,
    PayloadStatusEnum,
};
use std::{net::SocketAddr, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// How often the owner is asked again while it does not hold a block yet.
const POLL: Duration = Duration::from_millis(5);

/// Defers every execution question to the owner's node.
pub struct DelegatedExecutionLayer {
    owner: SocketAddr,
    wait: Duration,
    /// With the frame queue: takes committed blocks' transactions out of
    /// this key's queue, which no canonical chain of its own drains.
    committed: Option<std::sync::Arc<super::committed_frames::CommittedFrames>>,
}

impl DelegatedExecutionLayer {
    /// The layer `N42_EL_OWNER_RPC` asks for, if set. A value that is not a
    /// socket address is a configuration error, reported to the caller.
    pub fn configured() -> Result<Option<Self>, ElError> {
        let Ok(owner) = std::env::var("N42_EL_OWNER_RPC") else {
            return Ok(None);
        };
        let owner = owner
            .parse()
            .map_err(|error| ElError(format!("N42_EL_OWNER_RPC={owner}: {error}")))?;
        let wait = std::env::var("N42_EL_OWNER_WAIT_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(2_000);
        Ok(Some(Self {
            owner,
            wait: Duration::from_millis(wait),
            // Where the leader pushes whole blocks this key is sent no frames,
            // so its queue has nothing to drain.
            committed: (crate::frame_queue::frame_queue_enabled()
                && !std::env::var("N42_BLOCK_DIRECT_ONLY").is_ok_and(|value| value == "1"))
            .then(Default::default),
        }))
    }

    /// One `eth_getHeaderByHash` exchange with the owner: the JSON-RPC answer
    /// body.
    async fn owner_header_answer(&self, hash: B256) -> Result<String, ElError> {
        let body = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"eth_getHeaderByHash","params":["{hash:?}"]}}"#
        );
        let request = format!(
            "POST / HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.owner,
            body.len(),
        );
        let failed = |error: std::io::Error| ElError(format!("execution owner: {error}"));
        let mut response = Vec::with_capacity(2048);
        // An owner that accepts the connection and then stalls must not hold
        // this key's engine calls open: one exchange gets the whole wait.
        tokio::time::timeout(self.wait, async {
            let mut stream = tokio::net::TcpStream::connect(self.owner).await?;
            stream.write_all(request.as_bytes()).await?;
            stream.read_to_end(&mut response).await
        })
        .await
        .map_err(|_| ElError(format!("execution owner: no answer in {:?}", self.wait)))?
        .map_err(failed)?;
        let response = String::from_utf8_lossy(&response);
        let Some((head, answer)) = response.split_once("\r\n\r\n") else {
            return Err(ElError("execution owner: malformed HTTP response".into()));
        };
        if head
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked")
        {
            return Err(ElError(
                "execution owner: chunked HTTP answer not supported".into(),
            ));
        }
        Ok(answer.to_owned())
    }

    /// Whether the owner's canonical chain holds `hash`.
    async fn owner_holds(&self, hash: B256) -> Result<bool, ElError> {
        let answer = self.owner_header_answer(hash).await?;
        if answer.contains(r#""result":null"#) {
            Ok(false)
        } else if answer.contains(r#""result":{"#) {
            Ok(true)
        } else {
            Err(ElError(format!("execution owner: unexpected answer {answer:.200}")))
        }
    }
}

/// What is wrong with `payload` against its block's native header (filed under
/// the hash of its own bytes): the parent, the number, or the transactions.
/// An error if this node has no such header.
fn body_fault(payload: &ExecutionData) -> Result<Option<String>, ElError> {
    let hash = payload.block_hash();
    let header = n42_consensus::remembered_gov5_native_header(&hash)
        .ok_or_else(|| {
            ElError(format!(
                "the body of {hash} has no native header to check it"
            ))
        })?
        .header;
    if (payload.parent_hash(), payload.block_number()) != (header.parent_hash, header.number) {
        return Ok(Some(
            "the payload's parent or number is not the header's".into(),
        ));
    }
    let started = std::time::Instant::now();
    let transactions = payload.payload.transactions();
    let root =
        n42_execution::ordered_root::ordered_trie_root_parallel(transactions.len(), |i, out| {
            out.extend_from_slice(&transactions[i])
        });
    metrics::histogram!("n42_delegated_el_body_check_ms")
        .record(started.elapsed().as_secs_f64() * 1000.0);
    let right = root == header.transactions_root;
    if right {
        // Read by the proof of a leg whose voters hold the bodies.
        tracing::info!(target: "n42::el::delegated", %hash, transactions = payload.payload.transactions().len(), "body checked against its header");
    }
    Ok((!right).then(|| {
        format!(
            "the body's transactions root is {root}, the header's is {}",
            header.transactions_root
        )
    }))
}

/// RB-1: the header in an `eth_getHeaderByHash` answer, accepted only when it
/// hashes to `hash`. The hash is recomputed from the header fields; the
/// answer's own `hash` field is ignored. `Ok(None)` for a `null` result.
fn header_from_answer(hash: B256, answer: &str) -> Result<Option<OwnerHeader>, ElError> {
    #[derive(serde::Deserialize)]
    struct Answer {
        result: Option<alloy_consensus::Header>,
    }
    let parsed: Answer = serde_json::from_str(answer)
        .map_err(|error| ElError(format!("execution owner: header answer: {error}")))?;
    let Some(header) = parsed.result else {
        return Ok(None);
    };
    let computed = header.hash_slow();
    if computed != hash {
        return Err(ElError(format!(
            "execution owner: header for {hash} hashes to {computed}"
        )));
    }
    Ok(Some(OwnerHeader {
        parent_hash: header.parent_hash,
        number: header.number,
        timestamp: header.timestamp,
    }))
}

#[async_trait::async_trait]
impl ExecutionLayer for DelegatedExecutionLayer {
    async fn new_payload(&self, payload: ExecutionData) -> Result<PayloadStatus, ElError> {
        let hash = payload.block_hash();
        let started = std::time::Instant::now();
        // The body is checked, and the block's transaction hashes derived,
        // while the owner is asked.
        let payload = std::sync::Arc::new(payload);
        let imported = self.committed.is_some().then(|| {
            let payload = payload.clone();
            tokio::task::spawn_blocking(move || {
                super::committed_frames::ImportedBlock::of(&payload)
            })
        });
        let mut checked = Some(tokio::task::spawn_blocking(move || body_fault(&payload)));
        loop {
            if self.owner_holds(hash).await? {
                if let Some(checked) = checked.take()
                    && let Some(validation_error) = checked
                        .await
                        .map_err(|error| ElError(format!("body check: {error}")))??
                {
                    return Ok(PayloadStatus::from_status(PayloadStatusEnum::Invalid {
                        validation_error,
                    }));
                }
                metrics::histogram!("n42_delegated_el_wait_ms")
                    .record(started.elapsed().as_secs_f64() * 1000.0);
                if let (Some(committed), Some(imported)) = (&self.committed, imported)
                    && let Ok(block) = imported.await
                {
                    committed.imported(block);
                }
                return Ok(PayloadStatus::new(PayloadStatusEnum::Valid, Some(hash)));
            }
            if started.elapsed() >= self.wait {
                metrics::counter!("n42_delegated_el_timeout_total").increment(1);
                return Ok(PayloadStatus::from_status(PayloadStatusEnum::Syncing));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    async fn fork_choice_updated(
        &self,
        state: ForkchoiceState,
    ) -> Result<ForkchoiceUpdated, ElError> {
        // The owner moves its own head; this key has no chain to move.
        let status = if self.owner_holds(state.head_block_hash).await? {
            // Only the finalized block is committed; the head may run ahead.
            if let Some(committed) = self.committed.clone()
                && !state.finalized_block_hash.is_zero()
            {
                let head = state.finalized_block_hash;
                tokio::task::spawn_blocking(move || {
                    committed.committed(
                        crate::frame_queue::FrameQueue::global(),
                        n42_tx_types::FrameStore::global(),
                        head,
                    )
                });
            }
            PayloadStatus::new(PayloadStatusEnum::Valid, Some(state.head_block_hash))
        } else {
            PayloadStatus::from_status(PayloadStatusEnum::Syncing)
        };
        Ok(ForkchoiceUpdated::new(status))
    }

    async fn fork_choice_updated_with_attrs(
        &self,
        _state: ForkchoiceState,
        _attrs: PayloadAttributes,
    ) -> Result<ForkchoiceUpdated, ElError> {
        Err(ElError("this key does not own the execution layer and cannot build".into()))
    }

    async fn resolve_payload(
        &self,
        _id: PayloadId,
        _kind: ResolveKind,
    ) -> Option<Result<BuiltBlock, ElError>> {
        None
    }

    async fn owner_header(&self, hash: B256) -> Result<Option<OwnerHeader>, ElError> {
        let started = std::time::Instant::now();
        loop {
            if let Some(header) = header_from_answer(hash, &self.owner_header_answer(hash).await?)?
            {
                metrics::histogram!("n42_e1_owner_header_wait_ms")
                    .record(started.elapsed().as_secs_f64() * 1000.0);
                return Ok(Some(header));
            }
            if started.elapsed() >= self.wait {
                metrics::counter!("n42_e1_owner_header_timeout_total").increment(1);
                return Ok(None);
            }
            tokio::time::sleep(POLL).await;
        }
    }
}

#[cfg(test)]
mod stalled_owner_tests {
    use super::*;

    /// An owner that accepts the connection and never answers ends the
    /// exchange with an error once the wait has passed.
    #[tokio::test]
    async fn an_owner_that_accepts_and_stalls_is_given_up_on() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let owner = listener.local_addr().unwrap();
        // Hold accepted connections open without reading or writing.
        let held = tokio::spawn(async move {
            let mut open = Vec::new();
            loop {
                if let Ok((stream, _)) = listener.accept().await {
                    open.push(stream);
                }
            }
        });
        let layer = DelegatedExecutionLayer {
            owner,
            wait: Duration::from_millis(100),
            committed: None,
        };
        let answer = tokio::time::timeout(Duration::from_secs(5), layer.owner_holds(B256::ZERO))
            .await
            .expect("the exchange must end on its own");
        assert!(answer.unwrap_err().0.contains("no answer"));
        held.abort();
    }
}

#[cfg(test)]
mod owner_header_tests {
    use super::*;

    fn answer_for(header: &alloy_consensus::Header, claimed_hash: B256) -> String {
        // The answer shape of `eth_getHeaderByHash`: the header fields plus
        // the owner's own `hash` field, which the check must not trust.
        let mut value = serde_json::to_value(header).unwrap();
        value["hash"] = serde_json::json!(claimed_hash);
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": value}).to_string()
    }

    fn header() -> alloy_consensus::Header {
        alloy_consensus::Header {
            parent_hash: B256::repeat_byte(0x11),
            number: 42,
            timestamp: 1_700_000_000,
            gas_limit: 8_000_000_000,
            base_fee_per_gas: Some(7),
            ..Default::default()
        }
    }

    #[test]
    fn a_header_that_hashes_to_the_asked_hash_is_accepted() {
        let header = header();
        let hash = header.hash_slow();
        let got = header_from_answer(hash, &answer_for(&header, hash)).unwrap();
        assert_eq!(
            got,
            Some(OwnerHeader {
                parent_hash: header.parent_hash,
                number: 42,
                timestamp: 1_700_000_000
            })
        );
    }

    #[test]
    fn the_answers_own_hash_field_is_not_trusted() {
        let header = header();
        let asked = B256::repeat_byte(0x22);
        // The owner claims the asked hash, but the fields hash elsewhere.
        assert!(header_from_answer(asked, &answer_for(&header, asked)).is_err());
    }

    #[test]
    fn a_null_result_means_not_held_yet() {
        let answer = r#"{"jsonrpc":"2.0","id":1,"result":null}"#;
        assert_eq!(header_from_answer(B256::ZERO, answer).unwrap(), None);
    }
}

#[cfg(test)]
mod body_tests {
    use super::*;
    use alloy_consensus::{
        Block, BlockBody, Header, TxEnvelope, proofs::calculate_transaction_root,
    };
    use alloy_rpc_types_engine::ExecutionPayload;

    /// The payload of a block with `transactions` whose header commits to
    /// `committed`, and the block's hash.
    fn payload(
        transactions: &[TxEnvelope],
        committed: &[TxEnvelope],
        number: u64,
    ) -> ExecutionData {
        let header = Header {
            number,
            parent_hash: B256::repeat_byte(0x11),
            base_fee_per_gas: Some(7),
            withdrawals_root: Some(alloy_consensus::EMPTY_ROOT_HASH),
            transactions_root: calculate_transaction_root(committed),
            ..Default::default()
        };
        let native = n42_consensus::Gov5NativeHeader {
            header: header.clone(),
            mobile_registry_root: None,
        };
        let hash = n42_consensus::remember_gov5_native_header(&native.encode());
        let body = BlockBody {
            transactions: transactions.to_vec(),
            ommers: Vec::new(),
            withdrawals: Some(Vec::new().into()),
        };
        let (payload, sidecar) =
            ExecutionPayload::from_block_unchecked(hash, &Block { header, body });
        ExecutionData::new(payload, sidecar)
    }

    fn transactions(count: u64) -> Vec<TxEnvelope> {
        use alloy_consensus::{SignableTransaction, TxLegacy};
        (0..count)
            .map(|nonce| {
                TxLegacy {
                    nonce,
                    ..Default::default()
                }
                .into_signed(alloy_primitives::Signature::test_signature())
                .into()
            })
            .collect()
    }

    /// An owner that holds every block.
    async fn layer() -> (DelegatedExecutionLayer, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let owner = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut request = [0; 1024];
                let _ = stream.read(&mut request).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\n\r\n{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}",
                    )
                    .await;
            }
        });
        (
            DelegatedExecutionLayer {
                owner,
                wait: Duration::from_secs(5),
                committed: None,
            },
            task,
        )
    }

    #[tokio::test]
    async fn only_the_body_the_header_commits_to_is_valid() {
        let (layer, owner) = layer().await;
        let txs = transactions(3);
        let status = layer.new_payload(payload(&txs, &txs, 5)).await.unwrap();
        assert!(status.is_valid(), "{status:?}");
        for body in [&txs[..2], &[]] {
            let status = layer.new_payload(payload(body, &txs, 6)).await.unwrap();
            assert!(status.is_invalid(), "{status:?}");
        }
        let mut other = payload(&txs, &txs, 7);
        other.payload.as_v1_mut().parent_hash = B256::repeat_byte(0x12);
        assert!(layer.new_payload(other).await.unwrap().is_invalid());
        owner.abort();
    }

    #[tokio::test]
    async fn a_block_without_a_known_header_is_not_valid() {
        let (layer, owner) = layer().await;
        let mut unknown = payload(&[], &[], 8);
        unknown.payload.as_v1_mut().block_hash = B256::repeat_byte(0x33);
        assert!(layer.new_payload(unknown).await.is_err());
        owner.abort();
    }
}
