//! JSON-RPC `latest` is the consensus-committed head.
//!
//! The execution layer's canonical head can be a block consensus has not
//! committed: a leader building on a certified but uncommitted LockedQC block
//! `B` makes `B` reth's head through the build's forkchoice update. Every
//! JSON-RPC entry that reads "latest" must instead answer at the committed
//! head `N`, the block whose commit the orchestrator has finalized on the
//! execution layer ([`n42_consensus_service::committed_head`]).
//!
//! One resolver, [`CommittedTip::latest`], gives that number. The JSON-RPC
//! middleware ([`CommittedLatestLayer`]) rewrites a request's `latest` (and an
//! omitted block that defaults to it) into `N` before reth sees it:
//!
//! - `eth_blockNumber` answers `N`;
//! - a block parameter `latest` (or an EIP-1898 `{blockNumber: "latest"}`, or
//!   an omitted block that defaults to `latest`) becomes `N`;
//! - a block number above `N` answers as reth does for a block it does not
//!   have (`null`, or its "block not found" error), so `B` is not reachable
//!   by number. By hash nothing changes;
//! - `eth_getLogs` ranges end at `N`: `latest`/omitted bounds become `N`, a
//!   later `toBlock` is clamped to `N`, a `fromBlock` above `N` is empty;
//! - log and block filters (`eth_newFilter`, `eth_newBlockFilter`,
//!   `eth_getFilterChanges`, `eth_getFilterLogs`, `eth_uninstallFilter`) are
//!   kept here and polled up to `N`; pending-transaction filters stay reth's;
//! - `pending`, `safe`, `finalized` and `earliest` keep their meaning.
//!
//! A batch reads `N` once ([`CommittedPinLayer`]), and `N` never moves back,
//! so no two answers of one session disagree about `latest`.
//!
//! `eth_subscribe` `newHeads` and `logs` are fed from the committed head
//! instead of reth's canonical-state notifications
//! ([`CommittedTip::pubsub_module`]): each committed block once, in order,
//! including every block of a commit that advances several at once. Other
//! subscription kinds are reth's.
//!
//! Before the orchestrator's start-up has decided (published a head, or
//! explicitly decided to pass through), every request of that `latest` class
//! is refused with the retryable [`LATEST_UNAVAILABLE_CODE`]: reth's head may
//! then be a persisted block that was never committed. Numbers, hashes and
//! the other tags pass. A node without a committed head (an observer), or
//! one whose start-up decided to pass through, serves reth's answers
//! unchanged.

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::B256;
use jsonrpsee::{
    MethodResponse, Methods, PendingSubscriptionSink, RpcModule, SubscriptionMessage,
    SubscriptionSink,
    core::{
        SubscriptionResult,
        middleware::{Batch, BatchEntry, Notification, RpcServiceT},
        server::{BatchResponseBuilder, ResponsePayload},
    },
    types::{ErrorObject, ErrorObjectOwned, Id, Request, error::INVALID_PARAMS_CODE},
};
use n42_consensus_service::committed_head::{CommittedHeadHandle, HeadState};
use serde_json::{Map, Value, json, value::RawValue};
use std::{
    borrow::Cow,
    collections::HashMap,
    future::Future,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::watch;
use tower::Layer;
use tracing::{debug, info, warn};

/// Reads the execution layer's chain for the resolver.
pub trait ChainLookup: Send + Sync + 'static {
    /// The number of the canonical block `hash`.
    fn number_of(&self, hash: B256) -> Option<u64>;
    /// The hash of the canonical block `number`.
    fn hash_of(&self, number: u64) -> Option<B256>;
    /// The execution layer's canonical head number.
    fn best_number(&self) -> Option<u64>;
    /// The execution layer's `safe` block number.
    fn safe_number(&self) -> Option<u64> {
        None
    }
    /// The execution layer's `finalized` block number.
    fn finalized_number(&self) -> Option<u64> {
        None
    }
}

/// [`ChainLookup`] over a reth provider.
#[derive(Clone, Debug)]
pub struct ProviderChain<P>(pub P);

impl<P> ChainLookup for ProviderChain<P>
where
    P: reth_storage_api::BlockNumReader
        + reth_storage_api::BlockHashReader
        + reth_storage_api::BlockIdReader
        + Send
        + Sync
        + 'static,
{
    fn number_of(&self, hash: B256) -> Option<u64> {
        self.0.block_number(hash).ok().flatten()
    }

    fn hash_of(&self, number: u64) -> Option<B256> {
        self.0.block_hash(number).ok().flatten()
    }

    fn best_number(&self) -> Option<u64> {
        self.0.best_block_number().ok()
    }

    fn safe_number(&self) -> Option<u64> {
        self.0.safe_block_number().ok().flatten()
    }

    fn finalized_number(&self) -> Option<u64> {
        self.0.finalized_block_number().ok().flatten()
    }
}

/// What `latest` resolves to ([`CommittedTip::resolve_latest`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Latest {
    /// The committed head's number.
    Number(u64),
    /// No committed head is served: reth answers as it would.
    PassThrough,
    /// Not known yet: `latest`-class requests are refused, retryably.
    Unknown,
}

/// The error code of a `latest`-class request refused before the committed
/// head is known: EIP-1474's -32002 "resource unavailable".
pub const LATEST_UNAVAILABLE_CODE: i32 = -32002;
/// Its message.
pub const LATEST_UNAVAILABLE_MESSAGE: &str =
    "resource unavailable: committed head not yet known, retry";

/// The refusal of a `latest`-class request before the committed head is
/// known. `data.retryable` is true.
pub fn latest_unavailable() -> ErrorObjectOwned {
    ErrorObject::owned(
        LATEST_UNAVAILABLE_CODE,
        LATEST_UNAVAILABLE_MESSAGE,
        Some(json!({ "retryable": true })),
    )
}

/// The resolver of `latest`: the committed head's number.
#[derive(Clone, Default)]
pub struct CommittedTip {
    inner: Arc<TipInner>,
}

#[derive(Default)]
struct TipInner {
    head: Option<CommittedHeadHandle>,
    chain: OnceLock<Arc<dyn ChainLookup>>,
    /// The last head resolved to a number; never moves back.
    resolved: Mutex<Option<(B256, u64)>>,
    /// The execution head last reported as ahead of `latest`.
    held_reported: AtomicU64,
    /// A CP1 node's snapshot pivot P: its lowest state block, whose tags
    /// the init set to P itself.
    pivot: OnceLock<u64>,
}

impl std::fmt::Debug for CommittedTip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommittedTip")
            .field("attached", &self.is_attached())
            .field("resolved", &self.resolved())
            .finish()
    }
}

impl CommittedTip {
    /// The resolver of the head `head` publishes; `None`: no committed head
    /// (an observer), every request passes through.
    pub fn new(head: Option<CommittedHeadHandle>) -> Self {
        Self {
            inner: Arc::new(TipInner {
                head,
                ..Default::default()
            }),
        }
    }

    /// Whether a committed head is published to this resolver.
    pub fn is_attached(&self) -> bool {
        self.inner.head.is_some()
    }

    /// A CP1 node: the snapshot pivot `pivot` is the lowest block with
    /// state, and `safe = finalized = P` there (PR-A, accepted Q5).
    pub fn set_snapshot_pivot(&self, pivot: u64) {
        let _ = self.inner.pivot.set(pivot);
    }

    /// A CP1 node's first block with a body, P + 1: the lowest block whose
    /// logs it can read.
    fn first_body(&self) -> Option<u64> {
        self.inner.pivot.get().map(|pivot| pivot.saturating_add(1))
    }

    /// Gives the resolver the execution layer's chain. Once only.
    pub fn set_chain(&self, chain: Arc<dyn ChainLookup>) {
        let _ = self.inner.chain.set(chain);
    }

    fn resolved(&self) -> Option<(B256, u64)> {
        *self
            .inner
            .resolved
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Whether reth holds the head published last as canonical, at whatever
    /// height: `latest` then waits for nothing but the next commit.
    fn published_head_is_canonical(&self) -> bool {
        let published = self
            .inner
            .head
            .as_ref()
            .and_then(CommittedHeadHandle::current);
        published.is_none_or(|head| {
            self.inner.chain.get().is_some_and(|chain| {
                chain
                    .number_of(head.hash)
                    .is_some_and(|number| chain.hash_of(number) == Some(head.hash))
            })
        })
    }

    fn subscribe(&self) -> Option<watch::Receiver<HeadState>> {
        self.inner.head.as_ref().map(CommittedHeadHandle::subscribe)
    }

    fn hash_of(&self, number: u64) -> Option<B256> {
        self.inner.chain.get()?.hash_of(number)
    }

    /// The number `latest` names, once it is known.
    pub fn latest(&self) -> Option<u64> {
        match self.resolve_latest() {
            Latest::Number(number) => Some(number),
            Latest::PassThrough | Latest::Unknown => None,
        }
    }

    /// What `latest` is: the committed head's number; reth's own head on a
    /// node without a committed head or after start-up decided there is none
    /// to serve; unknown before that decision, or while the published head
    /// is not resolvable yet (then reth's head may be an uncommitted block).
    pub fn resolve_latest(&self) -> Latest {
        let Some(handle) = self.inner.head.as_ref() else {
            return Latest::PassThrough;
        };
        let head = match handle.state() {
            HeadState::Undecided => return Latest::Unknown,
            HeadState::PassThrough => return Latest::PassThrough,
            HeadState::Committed(head) => head,
        };
        let Some(chain) = self.inner.chain.get() else {
            return Latest::Unknown;
        };
        let number = {
            let mut resolved = self
                .inner
                .resolved
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            match *resolved {
                Some((hash, number)) if hash == head.hash => number,
                // Only once reth holds the head as canonical: the head is
                // published ahead of the forkchoice update that makes it so.
                previous => match chain
                    .number_of(head.hash)
                    .filter(|number| chain.hash_of(*number) == Some(head.hash))
                {
                    Some(number) if previous.is_none_or(|(_, before)| number >= before) => {
                        *resolved = Some((head.hash, number));
                        metrics::gauge!("n42_rpc_committed_head_number").set(number as f64);
                        debug!(target: "n42::rpc", number, hash = %head.hash, view = head.view,
                            "RPC latest advanced to the committed head");
                        number
                    }
                    Some(number) => {
                        // A committed head never moves back; keep the last.
                        let (_, before) = previous.expect("guarded above");
                        warn!(target: "n42::rpc", number, before, hash = %head.hash,
                            "committed head resolved below the previous one; latest stays");
                        before
                    }
                    None => {
                        metrics::counter!("n42_rpc_committed_head_unresolved_total").increment(1);
                        debug!(target: "n42::rpc", hash = %head.hash,
                            "committed head not found on the execution layer yet; latest stays");
                        // The last head resolved here is the one of the last
                        // request, which can lie blocks back: name the newest
                        // earlier head that reth holds as canonical.
                        let earlier = handle
                            .earlier()
                            .into_iter()
                            .take_while(|earlier| {
                                previous.is_none_or(|(hash, _)| hash != earlier.hash)
                            })
                            .find_map(|earlier| {
                                let number = chain.number_of(earlier.hash)?;
                                (chain.hash_of(number) == Some(earlier.hash)
                                    && previous.is_none_or(|(_, before)| number >= before))
                                .then_some((earlier.hash, number))
                            });
                        match earlier.or(previous) {
                            Some(found) => {
                                *resolved = Some(found);
                                metrics::gauge!("n42_rpc_committed_head_number")
                                    .set(found.1 as f64);
                                found.1
                            }
                            None => return Latest::Unknown,
                        }
                    }
                },
            }
        };
        self.note_execution_head(chain.as_ref(), number);
        Latest::Number(number)
    }

    /// The tags at `latest`: E14 holds `safe` (and `finalized`) at or below
    /// `latest - 1`. reth moves them in the forkchoice update that makes the
    /// next head canonical, which can land before `latest` moves to it; a
    /// tag above `latest - 1` is answered as `latest - 1`. The lowest state
    /// block is the exception, where all three tags name it: genesis, and a
    /// CP1 node's pivot P while `latest = P` (P - 1 has no state). Above P,
    /// `safe = latest - 1 >= P`.
    fn tags(&self, latest: u64) -> Tags {
        let lowest = latest == 0 || self.inner.pivot.get() == Some(&latest);
        let cap = if lowest { latest } else { latest - 1 };
        let chain = self.inner.chain.get();
        let capped = |tag: &'static str, number: Option<u64>| {
            number.map(|number| {
                if number > cap {
                    metrics::counter!("n42_rpc_tag_capped_total", "tag" => tag).increment(1);
                    debug!(target: "n42::rpc", tag, number, latest,
                        "RPC tag held below the committed head");
                }
                number.min(cap)
            })
        };
        Tags {
            latest,
            safe: capped("safe", chain.and_then(|chain| chain.safe_number())),
            finalized: capped(
                "finalized",
                chain.and_then(|chain| chain.finalized_number()),
            ),
        }
    }

    /// Records how far the execution head is ahead of `latest`.
    fn note_execution_head(&self, chain: &dyn ChainLookup, latest: u64) {
        let Some(best) = chain.best_number() else {
            return;
        };
        let held = best.saturating_sub(latest);
        metrics::gauge!("n42_rpc_latest_held_back_blocks").set(held as f64);
        if held == 0 {
            return;
        }
        metrics::counter!("n42_rpc_latest_held_back_total").increment(1);
        if self.inner.held_reported.swap(best, Ordering::Relaxed) != best {
            info!(target: "n42::rpc", latest, execution_head = best, held_back = held,
                "RPC latest held at the committed head; the execution head is ahead of it");
        }
    }

    /// Wires the resolver into the node's RPC: the chain lookup over
    /// `provider`, and `eth_subscribe` served from the committed head over
    /// reth's `eth` methods `eth`. Nothing without a committed head.
    pub fn install<P>(
        &self,
        provider: P,
        eth: impl IntoIterator<Item = Methods>,
        modules: &mut reth_rpc_builder::TransportRpcModules,
    ) -> eyre::Result<()>
    where
        P: reth_storage_api::BlockNumReader
            + reth_storage_api::BlockHashReader
            + reth_storage_api::BlockIdReader
            + Send
            + Sync
            + 'static,
    {
        if !self.is_attached() {
            return Ok(());
        }
        self.set_chain(Arc::new(ProviderChain(provider)));
        let mut methods = RpcModule::new(());
        for module in eth {
            methods.merge(module)?;
        }
        modules.replace_configured(self.pubsub_module(methods.into()))?;
        info!(target: "n42::rpc",
            "JSON-RPC latest, logs ranges, filters and newHeads/logs subscriptions follow the committed head");
        Ok(())
    }
}

/// `0x`-prefixed hex quantity.
fn quantity(number: u64) -> Value {
    Value::String(format!("{number:#x}"))
}

/// A block parameter: a quantity, a tag, or an EIP-1898 object.
#[derive(Debug, PartialEq)]
enum BlockRef {
    /// `latest`, `null` or an absent block number.
    Latest,
    Number(u64),
    /// Another tag (`pending`, `safe`, `finalized`, `earliest`) or a hash.
    Other,
}

fn block_ref(value: &Value) -> BlockRef {
    let text = match value {
        Value::Null => return BlockRef::Latest,
        Value::String(text) => text.as_str(),
        Value::Object(object) => match object.get("blockNumber") {
            Some(Value::String(text)) => text.as_str(),
            Some(Value::Null) | None if !object.contains_key("blockHash") => {
                return BlockRef::Latest;
            }
            _ => return BlockRef::Other,
        },
        _ => return BlockRef::Other,
    };
    // Read as the server reads it: tags in any case, `0X`, a quantity padded
    // to the length of a hash. A string this does not read is a hash or the
    // method's to reject.
    match text.parse::<BlockNumberOrTag>() {
        Ok(BlockNumberOrTag::Latest) => BlockRef::Latest,
        Ok(BlockNumberOrTag::Number(number)) => BlockRef::Number(number),
        _ => BlockRef::Other,
    }
}

/// Whether `value` is the `pending` tag, in any case.
fn is_pending(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|text| matches!(text.parse(), Ok(BlockNumberOrTag::Pending)))
}

/// Rewrites the range of a `trace_filter` filter as canonical quantities.
/// The server reads it with ruint (`0o5`, `5_`, a JSON number), which
/// [`block_ref`] does not; a filter the server's type rejects is an error.
fn canonical_trace_range(filter: &mut Map<String, Value>) -> Result<(), ErrorObjectOwned> {
    use alloy_rpc_types_trace::filter::TraceFilter;
    let parsed =
        serde_json::from_value::<TraceFilter>(Value::Object(filter.clone())).map_err(|error| {
            ErrorObject::owned(
                INVALID_PARAMS_CODE,
                format!("invalid trace filter: {error}"),
                None::<()>,
            )
        })?;
    for (field, number) in [
        ("fromBlock", parsed.from_block),
        ("toBlock", parsed.to_block),
    ] {
        match number {
            Some(number) => filter.insert(field.into(), quantity(number)),
            // An explicit null is an omitted end.
            None => filter.remove(field),
        };
    }
    // reth 2.11 ignores `blockHash` here and traces its range, by default
    // its own `latest`. The hash is dropped so that it cannot keep the
    // range from being ended at the committed head.
    filter.remove("blockHash");
    Ok(())
}

/// Whether a log filter names one block by its hash. The key alone does
/// not say so: the server reads `"blockHash": null` as no hash.
fn names_a_block_hash(filter: &Map<String, Value>) -> bool {
    filter.get("blockHash").is_some_and(|hash| !hash.is_null())
}

fn unreadable_params_error(method: &str) -> ErrorObjectOwned {
    ErrorObject::owned(
        INVALID_PARAMS_CODE,
        format!("{method}: invalid parameters"),
        None::<()>,
    )
}

/// Replaces the block in `slot` (a string or an EIP-1898 object) by `number`.
fn set_block(slot: &mut Value, number: u64) {
    match slot {
        Value::Object(object) => {
            object.insert("blockNumber".into(), quantity(number));
        }
        other => *other = quantity(number),
    }
}

/// The blocks the resolver names the tags with: `latest`, and `safe` and
/// `finalized` capped at `latest - 1` (`None`: reth answers the tag).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Tags {
    latest: u64,
    safe: Option<u64>,
    finalized: Option<u64>,
}

impl Tags {
    /// `latest` only; `safe` and `finalized` pass.
    const fn at(latest: u64) -> Self {
        Self {
            latest,
            safe: None,
            finalized: None,
        }
    }

    /// The number a `safe` or `finalized` block (a string or an EIP-1898
    /// object) is answered at.
    fn capped(&self, slot: &Value) -> Option<u64> {
        let text = match slot {
            Value::String(text) => text.as_str(),
            Value::Object(object) => object.get("blockNumber")?.as_str()?,
            _ => return None,
        };
        match text.parse() {
            Ok(BlockNumberOrTag::Safe) => self.safe,
            Ok(BlockNumberOrTag::Finalized) => self.finalized,
            _ => None,
        }
    }
}

/// Whether raw parameters name the `safe` or `finalized` tag.
fn names_a_held_tag(params: Option<&RawValue>) -> bool {
    params.is_some_and(|params| {
        // Tags are read in any case.
        let text = params.get().to_ascii_lowercase();
        text.contains("\"safe\"") || text.contains("\"finalized\"")
    })
}

/// What reth answers for a block it does not have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Beyond {
    /// `null`.
    Null,
    /// `[]`.
    Empty,
    /// -32001 "block not found: 0x..".
    NotFound,
    /// -32000 "block 0x.. not found" (tracing).
    TracingNotFound,
    /// -32602 "request beyond head block" (`eth_feeHistory`).
    PastHead,
}

/// How a method takes its block.
#[derive(Clone, Copy, Debug)]
struct BlockParam {
    /// Its index in the positional parameters.
    index: usize,
    /// Omitted means `latest`.
    defaults_to_latest: bool,
    /// The parameter is a call-bundle state context `{blockNumber, ..}`.
    state_context: bool,
    beyond: Beyond,
}

const fn param(index: usize, defaults_to_latest: bool, beyond: Beyond) -> BlockParam {
    BlockParam {
        index,
        defaults_to_latest,
        state_context: false,
        beyond,
    }
}

/// Every method this layer resolves a block parameter of.
fn block_param(method: &str) -> Option<BlockParam> {
    use Beyond::*;
    Some(match method {
        "eth_getBlockByNumber"
        | "eth_getHeaderByNumber"
        | "eth_getBlockReceipts"
        | "eth_getBlockTransactionCountByNumber"
        | "eth_getUncleCountByBlockNumber"
        | "eth_getUncleByBlockNumberAndIndex"
        | "eth_getTransactionByBlockNumberAndIndex"
        | "eth_getRawTransactionByBlockNumberAndIndex"
        | "trace_block"
        | "trace_replayBlockTransactions" => param(0, false, Null),
        "debug_getRawTransactions" => param(0, false, Empty),
        "debug_getRawHeader" | "debug_getRawBlock" | "debug_getRawReceipts" => {
            param(0, false, NotFound)
        }
        "debug_traceBlockByNumber" => param(0, false, TracingNotFound),
        "eth_getBalance"
        | "eth_getTransactionCount"
        | "eth_getCode"
        | "eth_call"
        | "eth_estimateGas"
        | "eth_createAccessList"
        | "eth_simulateV1"
        | "trace_callMany" => param(1, true, NotFound),
        "eth_getAccount" | "eth_getAccountInfo" => param(1, false, NotFound),
        "debug_traceCall" => param(1, true, TracingNotFound),
        "eth_feeHistory" => param(1, false, PastHead),
        "trace_call" | "eth_getStorageAt" | "eth_getProof" => param(2, true, NotFound),
        "eth_callMany" | "debug_traceCallMany" => BlockParam {
            index: 1,
            defaults_to_latest: true,
            state_context: true,
            beyond: NotFound,
        },
        _ => return None,
    })
}

/// The decision for one request at `latest` = `head`.
#[derive(Debug, PartialEq)]
enum Resolution {
    /// Forward unchanged.
    Pass,
    /// Forward with these parameters.
    Rewrite(Value),
    /// Answer with this.
    Answer(Result<Value, ErrorObjectOwned>),
}

fn beyond_answer(beyond: Beyond, requested: u64, head: u64) -> Result<Value, ErrorObjectOwned> {
    use reth_rpc_eth_types::EthApiError;
    let id = alloy_rpc_types_eth::BlockId::number(requested);
    match beyond {
        Beyond::Null => Ok(Value::Null),
        Beyond::Empty => Ok(json!([])),
        Beyond::NotFound => Err(EthApiError::HeaderNotFound(id).into()),
        Beyond::TracingNotFound => Err(EthApiError::TracingBlockNotFound(id).into()),
        Beyond::PastHead => Err(EthApiError::RequestBeyondHead { requested, head }.into()),
    }
}

/// Resolves `method`'s block against `head` (the committed number).
fn resolve(method: &str, params: Option<&RawValue>, head: u64) -> Resolution {
    resolve_at(method, params, &Tags::at(head))
}

/// [`resolve`], with `safe` and `finalized` answered as `tags` says.
fn resolve_at(method: &str, params: Option<&RawValue>, tags: &Tags) -> Resolution {
    let head = tags.latest;
    if method == "eth_blockNumber" {
        return Resolution::Answer(Ok(quantity(head)));
    }
    let logs = method == "eth_getLogs" || method == "trace_filter";
    let block = block_param(method);
    if !logs && block.is_none() {
        return Resolution::Pass;
    }
    let mut value = match params {
        Some(params) => match serde_json::from_str::<Value>(params.get()) {
            Ok(value) => value,
            // The server reads only the parameters the method declares, so
            // it may accept what does not parse as a whole (a trailing
            // `1e999`). What this layer cannot read it does not forward.
            Err(_) => return Resolution::Answer(Err(unreadable_params_error(method))),
        },
        None => Value::Array(Vec::new()),
    };
    let Value::Array(items) = &mut value else {
        // Named parameters are not resolved.
        return Resolution::Pass;
    };
    if logs {
        return match items.first_mut() {
            Some(Value::Object(filter)) => {
                let mut canonical = false;
                if method == "trace_filter" {
                    let before = filter.clone();
                    if let Err(error) = canonical_trace_range(filter) {
                        return Resolution::Answer(Err(error));
                    }
                    canonical = *filter != before;
                }
                match clamp_range_at(filter, tags) {
                    Range::Unchanged if canonical => Resolution::Rewrite(value),
                    Range::Unchanged => Resolution::Pass,
                    Range::Clamped => Resolution::Rewrite(value),
                    Range::Empty => Resolution::Answer(Ok(json!([]))),
                }
            }
            _ => Resolution::Pass,
        };
    }
    let block = block.expect("checked above");
    if items.len() < block.index {
        // Earlier parameters are missing; the method rejects the request.
        return Resolution::Pass;
    }
    if items.len() == block.index {
        if !block.defaults_to_latest {
            return Resolution::Pass;
        }
        items.push(if block.state_context {
            json!({ "blockNumber": quantity(head) })
        } else {
            quantity(head)
        });
        return Resolution::Rewrite(value);
    }
    let slot = &mut items[block.index];
    if block.state_context {
        match slot {
            Value::Null => *slot = json!({ "blockNumber": quantity(head) }),
            Value::Object(context) => match context.get("blockNumber") {
                None | Some(Value::Null) => {
                    context.insert("blockNumber".into(), quantity(head));
                }
                Some(number) => match block_ref(number) {
                    BlockRef::Latest => {
                        context.insert("blockNumber".into(), quantity(head));
                    }
                    BlockRef::Number(n) if n > head => {
                        return Resolution::Answer(beyond_answer(block.beyond, n, head));
                    }
                    _ => match tags.capped(number) {
                        Some(n) => {
                            context.insert("blockNumber".into(), quantity(n));
                        }
                        None => return Resolution::Pass,
                    },
                },
            },
            _ => return Resolution::Pass,
        }
        return Resolution::Rewrite(value);
    }
    match block_ref(slot) {
        BlockRef::Latest if !slot.is_null() || block.defaults_to_latest => {
            set_block(slot, head);
            Resolution::Rewrite(value)
        }
        BlockRef::Number(n) if n > head => Resolution::Answer(beyond_answer(block.beyond, n, head)),
        _ => match tags.capped(slot) {
            Some(n) => {
                set_block(slot, n);
                Resolution::Rewrite(value)
            }
            None => Resolution::Pass,
        },
    }
}

/// What [`clamp_range`] did to a range.
#[derive(Debug, PartialEq)]
enum Range {
    Unchanged,
    Clamped,
    /// It starts above `latest`.
    Empty,
}

/// Ends a log (or trace) filter's range at `head`.
fn clamp_range(filter: &mut Map<String, Value>, head: u64) -> Range {
    clamp_range_at(filter, &Tags::at(head))
}

/// [`clamp_range`], with `safe` and `finalized` bounds answered as `tags`
/// says.
fn clamp_range_at(filter: &mut Map<String, Value>, tags: &Tags) -> Range {
    let head = tags.latest;
    if names_a_block_hash(filter) {
        return Range::Unchanged;
    }
    // The server reads a null hash as no hash: an open range, clamped like
    // any other.
    let mut changed = filter.remove("blockHash").is_some();
    let tag = |filter: &Map<String, Value>, field: &str| {
        filter.get(field).map_or(BlockRef::Latest, block_ref)
    };
    // A range from `pending` keeps reth's pending-block meaning.
    if filter.get("fromBlock").is_some_and(is_pending) {
        return Range::Unchanged;
    }
    for field in ["fromBlock", "toBlock"] {
        if let Some(n) = filter.get(field).and_then(|slot| tags.capped(slot)) {
            filter.insert(field.into(), quantity(n));
            changed = true;
        }
    }
    match tag(filter, "fromBlock") {
        BlockRef::Latest => {
            filter.insert("fromBlock".into(), quantity(head));
            changed = true;
        }
        BlockRef::Number(n) if n > head => return Range::Empty,
        _ => {}
    }
    match tag(filter, "toBlock") {
        BlockRef::Latest => {
            filter.insert("toBlock".into(), quantity(head));
            changed = true;
        }
        BlockRef::Number(n) if n > head => {
            filter.insert("toBlock".into(), quantity(head));
            changed = true;
        }
        _ => {}
    }
    if changed {
        Range::Clamped
    } else {
        Range::Unchanged
    }
}

/// The `latest` a batch's calls share.
#[derive(Clone, Copy, Debug)]
struct PinnedLatest(Latest);

/// Reads `latest` once per batch, for every call in it.
#[derive(Clone, Debug, Default)]
pub struct CommittedPinLayer {
    tip: CommittedTip,
}

impl CommittedPinLayer {
    pub fn new(tip: CommittedTip) -> Self {
        Self { tip }
    }
}

impl<S> Layer<S> for CommittedPinLayer {
    type Service = CommittedPin<S>;

    fn layer(&self, inner: S) -> Self::Service {
        CommittedPin {
            inner,
            tip: self.tip.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct CommittedPin<S> {
    inner: S,
    tip: CommittedTip,
}

impl<S> RpcServiceT for CommittedPin<S>
where
    S: RpcServiceT<
            MethodResponse = MethodResponse,
            BatchResponse = MethodResponse,
            NotificationResponse = MethodResponse,
        > + Send
        + Sync
        + Clone
        + 'static,
{
    type MethodResponse = MethodResponse;
    type BatchResponse = MethodResponse;
    type NotificationResponse = MethodResponse;

    fn call<'a>(
        &self,
        request: Request<'a>,
    ) -> impl Future<Output = Self::MethodResponse> + Send + 'a {
        self.inner.call(request)
    }

    fn batch<'a>(
        &self,
        mut batch: Batch<'a>,
    ) -> impl Future<Output = Self::BatchResponse> + Send + 'a {
        if self.tip.is_attached() {
            let pinned = PinnedLatest(self.tip.resolve_latest());
            for entry in batch.iter_mut().flatten() {
                entry.extensions_mut().insert(pinned);
            }
        }
        self.inner.batch(batch)
    }

    fn notification<'a>(
        &self,
        notification: Notification<'a>,
    ) -> impl Future<Output = Self::NotificationResponse> + Send + 'a {
        self.inner.notification(notification)
    }
}

/// How long a filter lives without a poll (reth's default).
const FILTER_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Clone, Debug)]
enum FilterKind {
    Logs(Map<String, Value>),
    Blocks,
}

#[derive(Debug)]
struct Installed {
    kind: FilterKind,
    /// The first block the next poll reads.
    next: u64,
    polled: Instant,
}

/// The log and block filters installed while a committed head is known.
#[derive(Debug, Default)]
struct Filters {
    installed: Mutex<HashMap<String, Installed>>,
}

impl Filters {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Installed>> {
        let mut installed = self
            .installed
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        installed.retain(|_, filter| now.duration_since(filter.polled) < FILTER_TTL);
        installed
    }

    /// Installs a filter whose first poll reads from `next`.
    fn install(&self, kind: FilterKind, next: u64) -> String {
        let id = format!("{:#034x}", rand::random::<u128>());
        self.lock().insert(
            id.clone(),
            Installed {
                kind,
                next,
                polled: Instant::now(),
            },
        );
        id
    }
}

/// A filter request this layer serves.
#[derive(Debug, PartialEq)]
enum FilterOp {
    New(Map<String, Value>),
    NewBlocks,
    Changes(String),
    Logs(String),
    Uninstall(String),
}

/// Whether this layer may change `method`'s request or answer it.
fn reads_latest(method: &str) -> bool {
    matches!(
        method,
        "eth_blockNumber"
            | "eth_getLogs"
            | "trace_filter"
            | "eth_newFilter"
            | "eth_newBlockFilter"
            | "eth_getFilterChanges"
            | "eth_getFilterLogs"
            | "eth_uninstallFilter"
    ) || block_param(method).is_some()
}

/// The filter request `method` with `params`, if this layer serves it.
fn filter_op(
    method: &str,
    params: Option<&RawValue>,
) -> Option<Result<FilterOp, ErrorObjectOwned>> {
    let params = || -> Vec<Value> {
        params
            .and_then(|params| serde_json::from_str::<Vec<Value>>(params.get()).ok())
            .unwrap_or_default()
    };
    let id = || params().first().and_then(Value::as_str).map(str::to_owned);
    Some(Ok(match method {
        "eth_newBlockFilter" => FilterOp::NewBlocks,
        "eth_newFilter" => {
            let filter = params().into_iter().next()?;
            if let Err(error) =
                serde_json::from_value::<alloy_rpc_types_eth::Filter>(filter.clone())
            {
                return Some(Err(ErrorObject::owned(
                    INVALID_PARAMS_CODE,
                    format!("invalid filter: {error}"),
                    None::<()>,
                )));
            }
            match filter {
                Value::Object(filter) => FilterOp::New(filter),
                _ => return None,
            }
        }
        "eth_getFilterChanges" => FilterOp::Changes(id()?),
        "eth_getFilterLogs" => FilterOp::Logs(id()?),
        "eth_uninstallFilter" => FilterOp::Uninstall(id()?),
        _ => return None,
    }))
}

/// Resolves `latest` to the committed head for the requests behind it.
#[derive(Clone, Debug, Default)]
pub struct CommittedLatestLayer {
    tip: CommittedTip,
    filters: Arc<Filters>,
}

impl CommittedLatestLayer {
    pub fn new(tip: CommittedTip) -> Self {
        Self {
            tip,
            filters: Arc::default(),
        }
    }
}

impl<S> Layer<S> for CommittedLatestLayer {
    type Service = CommittedLatest<S>;

    fn layer(&self, inner: S) -> Self::Service {
        CommittedLatest {
            inner,
            tip: self.tip.clone(),
            filters: self.filters.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct CommittedLatest<S> {
    inner: S,
    tip: CommittedTip,
    filters: Arc<Filters>,
}

/// Whether a request is refused while `latest` is unknown: every request
/// the resolver would rewrite or answer (`latest`, `null`, omitted and
/// EIP-1898 `latest` blocks, `eth_blockNumber`, open log ranges) and the
/// filters it keeps. Numbers, hashes and the other tags pass.
fn refused_while_unknown(method: &str, params: Option<&RawValue>) -> bool {
    match filter_op(method, params) {
        Some(Ok(FilterOp::Uninstall(_))) => false,
        Some(_) => true,
        // No number is above `u64::MAX`: only `latest` changes anything.
        None => resolve(method, params, u64::MAX) != Resolution::Pass,
    }
}

/// Whether `params` are named: a non-empty JSON object.
fn named_params(params: Option<&RawValue>) -> bool {
    params
        .and_then(|params| serde_json::from_str::<Map<String, Value>>(params.get()).ok())
        .is_some_and(|named| !named.is_empty())
}

/// Whether `params` do not parse as a whole. The request envelope checks
/// their syntax only, and the server reads the declared parameters one by
/// one, so a value after them that no JSON value holds (`1e999`, a lone
/// surrogate) would hide the request from this layer and not from the
/// server.
fn unreadable_params(params: Option<&RawValue>) -> bool {
    params.is_some_and(|params| serde_json::from_str::<Value>(params.get()).is_err())
}

fn named_params_error(method: &str) -> ErrorObjectOwned {
    ErrorObject::owned(
        INVALID_PARAMS_CODE,
        format!("{method}: named parameters are not supported; send them by position"),
        None::<()>,
    )
}

/// What [`CommittedLatest::call`] does with a request.
enum Action {
    /// Refused: the committed head is not known yet.
    Unavailable,
    Forward(Option<Box<RawValue>>),
    Answer(Result<Value, ErrorObjectOwned>),
    Filter(FilterOp, u64),
}

fn response(id: Id<'_>, answer: Result<Value, ErrorObjectOwned>) -> MethodResponse {
    let id = id.into_owned();
    match answer {
        Ok(value) => MethodResponse::response(id, ResponsePayload::success(value), usize::MAX),
        Err(error) => MethodResponse::error(id, error),
    }
}

impl<S> CommittedLatest<S> {
    fn action(&self, request: &Request<'_>) -> Action {
        if !reads_latest(&request.method) {
            return Action::Forward(None);
        }
        let latest = match request.extensions.get::<PinnedLatest>() {
            Some(pinned) => pinned.0,
            None => self.tip.resolve_latest(),
        };
        let params = request.params.as_deref();
        let head = match latest {
            Latest::Number(head) => head,
            Latest::PassThrough => return Action::Forward(None),
            Latest::Unknown if unreadable_params(params) => {
                return Action::Answer(Err(unreadable_params_error(&request.method)));
            }
            Latest::Unknown if named_params(params) => {
                return Action::Answer(Err(named_params_error(&request.method)));
            }
            Latest::Unknown if refused_while_unknown(&request.method, params) => {
                return Action::Unavailable;
            }
            Latest::Unknown => return Action::Forward(None),
        };
        if unreadable_params(params) {
            return Action::Answer(Err(unreadable_params_error(&request.method)));
        }
        // Named parameters are read by none of the resolvers below: a
        // forwarded request would see the execution layer's `latest`, and a
        // filter would be installed there instead of here.
        if named_params(params) {
            return Action::Answer(Err(named_params_error(&request.method)));
        }
        if let Some(op) = filter_op(&request.method, params) {
            return match op {
                Ok(op) => Action::Filter(op, head),
                Err(error) => Action::Answer(Err(error)),
            };
        }
        let tags = if names_a_held_tag(params) {
            self.tip.tags(head)
        } else {
            Tags::at(head)
        };
        match resolve_at(&request.method, params, &tags) {
            Resolution::Pass => Action::Forward(None),
            Resolution::Rewrite(params) => {
                Action::Forward(serde_json::value::to_raw_value(&params).ok())
            }
            Resolution::Answer(answer) => Action::Answer(answer),
        }
    }
}

impl<S> CommittedLatest<S>
where
    S: RpcServiceT<
            MethodResponse = MethodResponse,
            BatchResponse = MethodResponse,
            NotificationResponse = MethodResponse,
        > + Send
        + Sync
        + Clone
        + 'static,
{
    /// `eth_getLogs` with `filter` at `head`, as the request `like`.
    async fn logs(
        &self,
        like: &Request<'_>,
        mut filter: Map<String, Value>,
        head: u64,
    ) -> MethodResponse {
        if clamp_range(&mut filter, head) == Range::Empty {
            return response(like.id.clone(), Ok(json!([])));
        }
        let params = serde_json::value::to_raw_value(&json!([filter])).ok();
        let mut request = Request::owned(
            "eth_getLogs".to_owned(),
            params,
            like.id.clone().into_owned(),
        );
        request.extensions = like.extensions.clone();
        self.inner.call(request).await
    }

    async fn filter(&self, request: Request<'_>, op: FilterOp, head: u64) -> MethodResponse {
        let id = request.id.clone();
        match op {
            FilterOp::New(filter) => {
                // As reth, the first poll starts at the head at install. A
                // CP1 node at its pivot has no body for it: there the first
                // poll starts at the first block with one, or it would be
                // refused and the blocks committed meanwhile skipped. A
                // filter with a range of its own is read at that range.
                // `fromBlock: "latest"` is the default spelled out.
                let ranged = names_a_block_hash(&filter)
                    || filter
                        .get("fromBlock")
                        .is_some_and(|from| block_ref(from) != BlockRef::Latest);
                let next = match self.tip.first_body() {
                    Some(first) if !ranged => head.max(first),
                    _ => head,
                };
                response(
                    id,
                    Ok(Value::String(
                        self.filters.install(FilterKind::Logs(filter), next),
                    )),
                )
            }
            FilterOp::NewBlocks => response(
                id,
                // As reth: the first poll starts at the head at install.
                Ok(Value::String(
                    self.filters.install(FilterKind::Blocks, head),
                )),
            ),
            FilterOp::Uninstall(filter) => {
                if self.filters.lock().remove(&filter).is_some() {
                    response(id, Ok(Value::Bool(true)))
                } else {
                    self.inner.call(request).await
                }
            }
            FilterOp::Logs(filter) => {
                let kind = self.filters.lock().get_mut(&filter).map(|installed| {
                    installed.polled = Instant::now();
                    installed.kind.clone()
                });
                match kind {
                    Some(FilterKind::Logs(criteria)) => self.logs(&request, criteria, head).await,
                    // As reth: a block filter has no logs.
                    Some(FilterKind::Blocks) => response(
                        id,
                        Err(ErrorObject::owned(
                            jsonrpsee::types::error::CALL_EXECUTION_FAILED_CODE,
                            "filter not found",
                            None::<()>,
                        )),
                    ),
                    None => self.inner.call(request).await,
                }
            }
            FilterOp::Changes(filter) => {
                let polled = self.filters.lock().get_mut(&filter).map(|installed| {
                    installed.polled = Instant::now();
                    let from = installed.next;
                    installed.next = installed.next.max(head + 1);
                    (installed.kind.clone(), from)
                });
                let Some((kind, from)) = polled else {
                    return self.inner.call(request).await;
                };
                if from > head {
                    return response(id, Ok(json!([])));
                }
                match kind {
                    FilterKind::Blocks => {
                        let hashes: Option<Vec<B256>> = (from..=head)
                            .map(|number| self.tip.hash_of(number))
                            .collect();
                        match hashes {
                            Some(hashes) => response(id, Ok(json!(hashes))),
                            None => response(
                                id,
                                Err(ErrorObject::owned(
                                    jsonrpsee::types::error::INTERNAL_ERROR_CODE,
                                    format!("block range {from:#x}..={head:#x} not found"),
                                    None::<()>,
                                )),
                            ),
                        }
                    }
                    FilterKind::Logs(mut criteria) => {
                        // As reth: an explicit range bound overrides the poll's.
                        if !names_a_block_hash(&criteria) {
                            criteria
                                .entry("fromBlock")
                                .or_insert_with(|| quantity(from));
                            criteria.entry("toBlock").or_insert_with(|| quantity(head));
                        }
                        self.logs(&request, criteria, head).await
                    }
                }
            }
        }
    }
}

impl<S> RpcServiceT for CommittedLatest<S>
where
    S: RpcServiceT<
            MethodResponse = MethodResponse,
            BatchResponse = MethodResponse,
            NotificationResponse = MethodResponse,
        > + Send
        + Sync
        + Clone
        + 'static,
{
    type MethodResponse = MethodResponse;
    type BatchResponse = MethodResponse;
    type NotificationResponse = MethodResponse;

    fn call<'a>(
        &self,
        mut request: Request<'a>,
    ) -> impl Future<Output = Self::MethodResponse> + Send + 'a {
        let action = self.action(&request);
        let service = self.clone();
        async move {
            match action {
                Action::Forward(params) => {
                    if let Some(params) = params {
                        metrics::counter!("n42_rpc_latest_resolved_total").increment(1);
                        request.params = Some(Cow::Owned(params));
                    }
                    service.inner.call(request).await
                }
                Action::Answer(answer) => {
                    if block_param(&request.method).is_some() || request.method == "eth_getLogs" {
                        metrics::counter!("n42_rpc_beyond_committed_total").increment(1);
                    }
                    response(request.id, answer)
                }
                Action::Filter(op, head) => service.filter(request, op, head).await,
                Action::Unavailable => {
                    metrics::counter!("n42_rpc_latest_unavailable_total").increment(1);
                    debug!(target: "n42::rpc", method = %request.method,
                        "latest-class request refused: the committed head is not known yet");
                    response(request.id, Err(latest_unavailable()))
                }
            }
        }
    }

    fn batch<'a>(&self, batch: Batch<'a>) -> impl Future<Output = Self::BatchResponse> + Send + 'a {
        let service = self.clone();
        async move {
            let touched = batch.iter().any(|entry| {
                matches!(entry, Ok(BatchEntry::Call(request))
                    if !matches!(service.action(request), Action::Forward(None)))
            });
            if !touched {
                return service.inner.batch(batch).await;
            }
            // Entry by entry, in order, through `call`.
            let mut builder = BatchResponseBuilder::new_with_limit(usize::MAX);
            let mut got_notification = false;
            for entry in batch {
                let response = match entry {
                    Ok(BatchEntry::Call(request)) => service.call(request).await,
                    Ok(BatchEntry::Notification(notification)) => {
                        service.inner.notification(notification).await;
                        got_notification = true;
                        continue;
                    }
                    Err(error) => {
                        let (error, id) = error.into_parts();
                        MethodResponse::error(id, error)
                    }
                };
                if let Err(too_large) = builder.append(response) {
                    return too_large;
                }
            }
            if builder.is_empty() && got_notification {
                MethodResponse::notification()
            } else {
                MethodResponse::from_batch(builder.finish())
            }
        }
    }

    fn notification<'a>(
        &self,
        notification: Notification<'a>,
    ) -> impl Future<Output = Self::NotificationResponse> + Send + 'a {
        self.inner.notification(notification)
    }
}

/// How soon a subscription looks again whether reth holds the published head
/// as canonical. Each look that finds nothing new doubles the wait, up to
/// [`CANONICAL_RECHECK_MAX`]; a commit starts over.
const CANONICAL_RECHECK: Duration = Duration::from_millis(50);
/// The longest wait between two looks.
const CANONICAL_RECHECK_MAX: Duration = Duration::from_secs(1);

/// What a committed-head subscription emits per block.
#[derive(Clone, Debug)]
enum Feed {
    Heads,
    /// Logs matching this filter's addresses and topics.
    Logs(Map<String, Value>),
}

impl Feed {
    async fn items_at(&self, eth: &Methods, number: u64) -> Result<Vec<Value>, String> {
        match self {
            Self::Heads => eth
                .call::<_, Option<Value>>("eth_getHeaderByNumber", [quantity(number)])
                .await
                .map_err(|error| error.to_string())?
                .map(|header| vec![header])
                .ok_or_else(|| format!("header {number:#x} not found")),
            Self::Logs(criteria) => {
                let mut filter = criteria.clone();
                filter.insert("fromBlock".into(), quantity(number));
                filter.insert("toBlock".into(), quantity(number));
                eth.call::<_, Vec<Value>>("eth_getLogs", [Value::Object(filter)])
                    .await
                    .map_err(|error| error.to_string())
            }
        }
    }
}

impl CommittedTip {
    /// `eth_subscribe`/`eth_unsubscribe` with `newHeads` and `logs` fed from
    /// the committed head; other kinds are passed to reth's `eth` methods.
    pub fn pubsub_module(&self, eth: Methods) -> RpcModule<()> {
        let mut module = RpcModule::new(());
        let tip = self.clone();
        module
            .register_subscription(
                "eth_subscribe",
                "eth_subscription",
                "eth_unsubscribe",
                move |params, pending, _, _| {
                    let tip = tip.clone();
                    let eth = eth.clone();
                    async move {
                        let params: Vec<Value> = params.parse().unwrap_or_default();
                        let feed = match params.first().and_then(Value::as_str) {
                            Some("newHeads") => Some(Feed::Heads),
                            Some("logs") => match logs_criteria(params.get(1)) {
                                Ok(criteria) => Some(Feed::Logs(criteria)),
                                Err(error) => {
                                    pending.reject(error).await;
                                    return Ok(());
                                }
                            },
                            _ => None,
                        };
                        match (feed, tip.resolve_latest()) {
                            (Some(_), Latest::Unknown) => {
                                metrics::counter!("n42_rpc_latest_unavailable_total").increment(1);
                                pending.reject(latest_unavailable()).await;
                                Ok(())
                            }
                            (Some(feed), Latest::Number(_)) => {
                                subscribe_committed(tip, eth, feed, pending).await
                            }
                            _ => delegate(eth, params, pending).await,
                        }
                    }
                },
            )
            .expect("eth_subscribe registers once");
        module
    }
}

/// The addresses and topics of a `logs` subscription; ranges do not apply.
fn logs_criteria(filter: Option<&Value>) -> Result<Map<String, Value>, ErrorObjectOwned> {
    let Some(filter) = filter.filter(|filter| !filter.is_null()) else {
        return Ok(Map::new());
    };
    serde_json::from_value::<alloy_rpc_types_eth::Filter>(filter.clone()).map_err(|error| {
        ErrorObject::owned(
            INVALID_PARAMS_CODE,
            format!("Invalid params for logs: {error}"),
            None::<()>,
        )
    })?;
    let mut criteria = filter.as_object().cloned().unwrap_or_default();
    for field in ["fromBlock", "toBlock", "blockHash"] {
        criteria.remove(field);
    }
    Ok(criteria)
}

async fn subscribe_committed(
    tip: CommittedTip,
    eth: Methods,
    feed: Feed,
    pending: PendingSubscriptionSink,
) -> SubscriptionResult {
    let Some(changes) = tip.subscribe() else {
        return Ok(());
    };
    // Read before the client has its answer: a block committed right after
    // the answer is one it must get.
    let emitted = tip.latest();
    let sink = pending.accept().await?;
    tokio::spawn(pipe_committed(tip, eth, feed, sink, changes, emitted));
    Ok(())
}

/// Sends `feed` for every committed block after the one current at the
/// subscription, each once, in order.
async fn pipe_committed(
    tip: CommittedTip,
    eth: Methods,
    feed: Feed,
    sink: SubscriptionSink,
    mut changes: watch::Receiver<HeadState>,
    mut emitted: Option<u64>,
) {
    // The head may have been published before the subscription.
    let mut waiting = true;
    let mut recheck = CANONICAL_RECHECK;
    loop {
        tokio::select! {
            _ = sink.closed() => return,
            changed = changes.changed() => {
                if changed.is_err() {
                    return;
                }
                recheck = CANONICAL_RECHECK;
            }
            () = tokio::time::sleep(recheck), if waiting => {
                recheck = (recheck * 2).min(CANONICAL_RECHECK_MAX);
            }
        }
        // The head is published ahead of its forkchoice update, and nothing
        // wakes this task when that is done. Asked before `latest` is read:
        // the head may become canonical in between.
        waiting = !tip.published_head_is_canonical();
        let Some(head) = tip.latest() else {
            continue;
        };
        let mut next = emitted.map_or(head, |emitted| emitted + 1);
        while next <= head {
            let items = match feed.items_at(&eth, next).await {
                Ok(items) => items,
                Err(error) => {
                    // Retried from this block at the next look.
                    waiting = true;
                    metrics::counter!("n42_rpc_committed_subscription_errors_total").increment(1);
                    warn!(target: "n42::rpc", number = next, %error,
                        "committed-head subscription could not read a committed block");
                    break;
                }
            };
            for item in items {
                let Ok(message) =
                    SubscriptionMessage::new(sink.method_name(), sink.subscription_id(), &item)
                else {
                    return;
                };
                if sink.send(message).await.is_err() {
                    return;
                }
            }
            emitted = Some(next);
            next += 1;
        }
    }
}

/// Serves the subscription `params` from reth's `eth` methods.
async fn delegate(
    eth: Methods,
    params: Vec<Value>,
    pending: PendingSubscriptionSink,
) -> SubscriptionResult {
    let mut upstream = match eth.subscribe("eth_subscribe", params, 1024).await {
        Ok(upstream) => upstream,
        Err(jsonrpsee::core::server::MethodsError::JsonRpc(error)) => {
            pending.reject(error).await;
            return Ok(());
        }
        Err(error) => {
            pending
                .reject(ErrorObject::owned(
                    jsonrpsee::types::error::INTERNAL_ERROR_CODE,
                    error.to_string(),
                    None::<()>,
                ))
                .await;
            return Ok(());
        }
    };
    let sink = pending.accept().await?;
    tokio::spawn(async move {
        loop {
            let item = tokio::select! {
                _ = sink.closed() => return,
                item = upstream.next::<Value>() => item,
            };
            let Some(Ok((item, _))) = item else {
                return;
            };
            let Ok(message) =
                SubscriptionMessage::new(sink.method_name(), sink.subscription_id(), &item)
            else {
                return;
            };
            if sink.send(message).await.is_err() {
                return;
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests;
