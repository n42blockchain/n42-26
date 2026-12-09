//! CP1 section 7 (n42-rs `docs/CP1_CHECKPOINT_START.md`, ruling 5): no
//! history below the snapshot.
//!
//! A node started from a checkpoint bundle at H holds real headers from
//! `headersFrom = max(H-255, 1)`, state from H and bodies, receipts and logs
//! from H+1; below `headersFrom` reth's init left zero-hash dummy headers
//! that must never be served. This JSON-RPC middleware sits in front of the
//! method router and, before any provider is read:
//!
//! - answers `n42_lowestAvailableBlock` with
//!   `{number, hash, stateFrom, headersFrom}` (on a node synced from
//!   genesis: zeros and the genesis hash, so `hash` is always hash(`number`));
//! - fails a request for a block, header, receipt, log or state below what
//!   the node holds with `-32010` "block below the snapshot" and
//!   `data = {requested, lowestAvailableBlock, stateFrom, headersFrom}`;
//! - maps the tag `earliest` to the lowest block of the request's kind:
//!   `headersFrom` for headers, `number` for blocks and logs, `stateFrom` for
//!   state;
//! - still serves block 0 (genesis is stored for real) for header and block
//!   requests;
//! - gates the range methods by both ends of their range: `eth_getLogs` and
//!   `eth_newFilter` (`fromBlock`, `toBlock`, `blockHash`), and
//!   `trace_filter` (`fromBlock`, `toBlock`, `blockHash`; traces need bodies,
//!   so the lowest block is `number`, and block 0 is refused like any other
//!   block below it). `eth_newFilter` reaches this layer only on a node
//!   without a committed head, where it is refused when it is installed.
//!   With a committed head [`crate::committed_rpc`] keeps the filter and
//!   reads it through `eth_getLogs`, so the refusal comes when the filter is
//!   read;
//! - reads every block parameter with the server's own types, so each
//!   spelling the server accepts is checked, and answers "invalid params"
//!   (`-32602`) to what it cannot read on a gated method: a block or filter
//!   the server's types reject, and named (object) parameters. It never
//!   forwards a gated request it has not checked.
//!
//! The init indexes the real headers `headersFrom..=H` by hash, and reth
//! reads each as a block with an empty body (H included: the bundle carries
//! header H, not its body). Those bodies are placeholders, never served: a
//! request naming one of these hashes ([`SnapshotHashes`]) is gated by the
//! block number the hash stands for, like a request by number. Other hashes
//! pass; below `headersFrom` no block is indexed by hash.
//!
//! With JSON-RPC `latest` at the committed head
//! ([`crate::committed_rpc`]), a node just started from the snapshot has
//! `latest = H` until the first block above H commits: `eth_blockNumber`,
//! headers and state at `latest` answer, while a block, its receipts or its
//! logs at `latest` fail with `-32010` (H's body is not held).

use alloy_primitives::B256;
use futures::{StreamExt, stream};
use jsonrpsee::{
    MethodResponse,
    core::{
        middleware::{Batch, BatchEntry, Notification, RpcServiceT},
        server::{BatchResponseBuilder, ResponsePayload},
    },
    types::{ErrorObject, Request},
};
use serde_json::{Value, json, value::RawValue};
use std::{
    borrow::Cow,
    collections::HashMap,
    future::Future,
    sync::{Arc, OnceLock},
};
use tower::Layer;

/// The method this layer answers itself.
pub const LOWEST_AVAILABLE_BLOCK_METHOD: &str = "n42_lowestAvailableBlock";
/// The error code of a request below the snapshot.
pub const BELOW_SNAPSHOT_CODE: i32 = -32010;
/// Its message.
pub const BELOW_SNAPSHOT_MESSAGE: &str = "block below the snapshot";

/// What a CP1 node holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotBounds {
    /// H+1: the first block with a body and receipts.
    pub number: u64,
    /// hash(H+1).
    pub hash: B256,
    /// H: the first block whose state is readable.
    pub state_from: u64,
    /// max(H-255, 1): the first real header.
    pub headers_from: u64,
}

impl SnapshotBounds {
    /// The bounds of a node started from a snapshot at `h`, whose next block
    /// has hash `next_hash`.
    pub fn at(h: u64, next_hash: B256) -> Self {
        Self {
            number: h + 1,
            hash: next_hash,
            state_from: h,
            headers_from: h.saturating_sub(255).max(1),
        }
    }

    /// The bounds of a node synced from genesis: every field 0 and the hash
    /// the genesis hash (`hash` is always hash(`number`); ruling at n42-rs
    /// a9a0741b8). Nothing is gated.
    pub fn genesis(genesis_hash: B256) -> Self {
        Self {
            number: 0,
            hash: genesis_hash,
            state_from: 0,
            headers_from: 0,
        }
    }

    fn is_snapshot(&self) -> bool {
        self.number > 0
    }

    fn lowest_available_block(&self) -> Value {
        json!({
            "number": format!("{:#x}", self.number),
            "hash": self.hash,
            "stateFrom": format!("{:#x}", self.state_from),
            "headersFrom": format!("{:#x}", self.headers_from),
        })
    }

    fn lowest(&self, kind: Kind) -> u64 {
        match kind {
            Kind::Header => self.headers_from,
            Kind::Block | Kind::Logs | Kind::Traces => self.number,
            Kind::State => self.state_from,
        }
    }

    fn below_error(&self, requested: u64) -> ErrorObject<'static> {
        ErrorObject::owned(
            BELOW_SNAPSHOT_CODE,
            BELOW_SNAPSHOT_MESSAGE,
            Some(json!({
                "requested": format!("{requested:#x}"),
                "lowestAvailableBlock": format!("{:#x}", self.number),
                "stateFrom": format!("{:#x}", self.state_from),
                "headersFrom": format!("{:#x}", self.headers_from),
            })),
        )
    }
}

/// The hashes a CP1 init indexed below the first block with a body:
/// `headersFrom..=H`, each with its number. Filled once, from the provider,
/// before the server starts; empty on a node synced from genesis.
#[derive(Clone, Debug, Default)]
pub struct SnapshotHashes(Arc<OnceLock<HashMap<B256, u64>>>);

impl SnapshotHashes {
    /// Records `hashes`; `false` if already filled.
    pub fn fill(&self, hashes: impl IntoIterator<Item = (B256, u64)>) -> bool {
        self.0.set(hashes.into_iter().collect()).is_ok()
    }

    /// Reads hash(`headersFrom..=H`) from `provider`. Nothing on a node
    /// synced from genesis.
    pub fn fill_from<P>(
        &self,
        provider: &P,
        bounds: &SnapshotBounds,
    ) -> reth_storage_api::errors::ProviderResult<()>
    where
        P: reth_storage_api::BlockHashReader,
    {
        if !bounds.is_snapshot() {
            return Ok(());
        }
        let hashes = provider.canonical_hashes_range(bounds.headers_from, bounds.number)?;
        let numbers = bounds.headers_from..bounds.number;
        if hashes.len() as u64 != numbers.end - numbers.start {
            return Err(reth_storage_api::errors::ProviderError::HeaderNotFound(
                numbers.end.saturating_sub(1).into(),
            ));
        }
        self.fill(hashes.into_iter().zip(numbers));
        Ok(())
    }

    /// The number `hash` stands for, if the init indexed it.
    pub fn number(&self, hash: &B256) -> Option<u64> {
        self.0.get()?.get(hash).copied()
    }
}

/// What a request reads at its block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Header,
    Block,
    State,
    Logs,
    /// `trace_filter`: a range of blocks by plain quantities.
    Traces,
}

/// Where a gated method takes its block: (kind, parameter index).
fn gated(method: &str) -> Option<(Kind, usize)> {
    Some(match method {
        "eth_getHeaderByNumber" | "debug_getRawHeader" => (Kind::Header, 0),
        "eth_getBlockByNumber"
        | "eth_getBlockByHash"
        | "eth_getBlockTransactionCountByHash"
        | "eth_getUncleCountByBlockHash"
        | "eth_getUncleByBlockHashAndIndex"
        | "eth_getTransactionByBlockHashAndIndex"
        | "eth_getRawTransactionByBlockHashAndIndex"
        | "debug_traceBlockByHash"
        | "eth_getBlockReceipts"
        | "eth_getBlockTransactionCountByNumber"
        | "eth_getUncleCountByBlockNumber"
        | "eth_getUncleByBlockNumberAndIndex"
        | "eth_getTransactionByBlockNumberAndIndex"
        | "eth_getRawTransactionByBlockNumberAndIndex"
        | "debug_getRawBlock"
        | "debug_getRawReceipts"
        | "debug_getRawTransactions"
        | "debug_traceBlockByNumber"
        | "trace_block"
        | "trace_replayBlockTransactions" => (Kind::Block, 0),
        "eth_getBalance"
        | "eth_getTransactionCount"
        | "eth_getCode"
        | "eth_call"
        | "eth_estimateGas"
        | "eth_createAccessList"
        | "eth_getAccountInfo"
        | "eth_getAccount"
        | "debug_traceCall" => (Kind::State, 1),
        "eth_getStorageAt" | "eth_getProof" => (Kind::State, 2),
        "eth_getLogs" | "eth_newFilter" => (Kind::Logs, 0),
        "trace_filter" => (Kind::Traces, 0),
        _ => return None,
    })
}

/// The decision for one request.
#[derive(Debug, PartialEq)]
enum Gate {
    /// Forward unchanged.
    Pass,
    /// Forward with these parameters (`earliest` mapped).
    Rewrite(Value),
    /// Answer with this error.
    Refuse(u64),
    /// Answer "invalid params": the gate cannot read the request.
    Invalid(String),
}

/// One way the server may read a block parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reading {
    Number(u64),
    Earliest,
    /// `latest`, `pending`, `safe` or `finalized`: never below the snapshot.
    Tag,
    Hash(B256),
}

impl From<alloy_eips::BlockNumberOrTag> for Reading {
    fn from(block: alloy_eips::BlockNumberOrTag) -> Self {
        use alloy_eips::BlockNumberOrTag::*;
        match block {
            Number(n) => Self::Number(n),
            Earliest => Self::Earliest,
            Latest | Pending | Safe | Finalized => Self::Tag,
        }
    }
}

/// Every way the server may read `value` as a block: as a number or tag
/// (`eth_getBlockByNumber` and the like) and as a block id (a hash, or an
/// EIP-1898 object). The server's own types do the reading, so the gate
/// accepts exactly the spellings the server accepts: tags in any case, an
/// upper-case `0X`, a quantity padded with zeros to the length of a hash.
/// The gate does not know which of the two types a method takes, so a
/// string both read is checked both ways. `hash_only`: the parameter of a
/// by-hash method, a hash and nothing else. Empty when nothing reads it.
fn readings(value: &Value, hash_only: bool) -> Vec<Reading> {
    if hash_only {
        return serde_json::from_value::<B256>(value.clone())
            .map(Reading::Hash)
            .into_iter()
            .collect();
    }
    let mut readings = Vec::new();
    if let Ok(block) = serde_json::from_value::<alloy_eips::BlockNumberOrTag>(value.clone()) {
        readings.push(block.into());
    }
    match serde_json::from_value::<alloy_eips::BlockId>(value.clone()) {
        Ok(alloy_eips::BlockId::Number(block)) => readings.push(block.into()),
        Ok(alloy_eips::BlockId::Hash(hash)) => readings.push(Reading::Hash(hash.block_hash)),
        Err(_) => {}
    }
    readings.dedup();
    readings
}

/// Replaces the block in `slot` (a string or an EIP-1898 object) by `number`.
fn set_block(slot: &mut Value, number: u64) {
    let quantity = Value::String(format!("{number:#x}"));
    match slot {
        Value::Object(object) => {
            object.insert("blockNumber".into(), quantity);
        }
        other => *other = quantity,
    }
}

/// Why the gate does not forward a request.
#[derive(Debug, PartialEq)]
enum Refusal {
    /// A block below what the node holds.
    Below(u64),
    /// Parameters the gate cannot read. It never forwards what it has not
    /// checked.
    Unreadable(String),
}

/// Checks one reading against the lowest block of `kind`. `Ok(true)` when
/// it is `earliest`, which the caller maps.
fn check_reading(
    reading: Reading,
    kind: Kind,
    bounds: &SnapshotBounds,
    hashes: &SnapshotHashes,
) -> Result<bool, Refusal> {
    let lowest = bounds.lowest(kind);
    match reading {
        // Genesis is stored for real; its header and block are served.
        Reading::Number(0) if matches!(kind, Kind::Header | Kind::Block) => Ok(false),
        Reading::Number(n) if n < lowest => Err(Refusal::Below(n)),
        Reading::Hash(hash) => match hashes.number(&hash) {
            Some(n) if n < lowest => Err(Refusal::Below(n)),
            _ => Ok(false),
        },
        Reading::Earliest => Ok(true),
        Reading::Number(_) | Reading::Tag => Ok(false),
    }
}

/// Checks one block parameter; maps `earliest` in place.
fn check_ref(
    slot: &mut Value,
    hash_only: bool,
    kind: Kind,
    bounds: &SnapshotBounds,
    hashes: &SnapshotHashes,
    rewritten: &mut bool,
) -> Result<(), Refusal> {
    // An explicit null is an omitted block: `latest`.
    if slot.is_null() {
        return Ok(());
    }
    let readings = readings(slot, hash_only);
    if readings.is_empty() {
        return Err(Refusal::Unreadable(format!("invalid block: {slot}")));
    }
    let mut earliest = false;
    for reading in readings {
        earliest |= check_reading(reading, kind, bounds, hashes)?;
    }
    if earliest {
        set_block(slot, bounds.lowest(kind));
        *rewritten = true;
    }
    Ok(())
}

/// Checks an `eth_getLogs` / `eth_newFilter` filter, read as the server
/// reads it; maps `earliest` in place.
fn check_log_filter(
    filter: &mut Value,
    bounds: &SnapshotBounds,
    hashes: &SnapshotHashes,
    rewritten: &mut bool,
) -> Result<(), Refusal> {
    use alloy_rpc_types_eth::{Filter, FilterBlockOption};
    let parsed = serde_json::from_value::<Filter>(filter.clone())
        .map_err(|error| Refusal::Unreadable(format!("invalid filter: {error}")))?;
    let lowest = bounds.lowest(Kind::Logs);
    match parsed.block_option {
        FilterBlockOption::AtBlockHash(hash) => {
            check_reading(Reading::Hash(hash), Kind::Logs, bounds, hashes)?;
        }
        FilterBlockOption::Range {
            from_block,
            to_block,
        } => {
            for (field, block) in [("fromBlock", from_block), ("toBlock", to_block)] {
                let Some(block) = block else { continue };
                if check_reading(block.into(), Kind::Logs, bounds, hashes)?
                    && let Value::Object(filter) = filter
                {
                    filter.insert(field.into(), Value::String(format!("{lowest:#x}")));
                    *rewritten = true;
                }
            }
        }
    }
    Ok(())
}

/// Checks a `trace_filter` filter, read as the server reads it: plain
/// quantities for the range, or a block hash.
fn check_trace_filter(
    filter: &Value,
    bounds: &SnapshotBounds,
    hashes: &SnapshotHashes,
) -> Result<(), Refusal> {
    use alloy_rpc_types_trace::filter::TraceFilter;
    let parsed = serde_json::from_value::<TraceFilter>(filter.clone())
        .map_err(|error| Refusal::Unreadable(format!("invalid trace filter: {error}")))?;
    // An omitted end defaults to `latest`.
    for number in [parsed.from_block, parsed.to_block].into_iter().flatten() {
        check_reading(Reading::Number(number), Kind::Traces, bounds, hashes)?;
    }
    if let Some(hash) = parsed.block_hash {
        check_reading(Reading::Hash(hash), Kind::Traces, bounds, hashes)?;
    }
    Ok(())
}

fn gate(
    method: &str,
    params: Option<&RawValue>,
    bounds: &SnapshotBounds,
    hashes: &SnapshotHashes,
) -> Gate {
    let Some((kind, index)) = gated(method) else {
        return Gate::Pass;
    };
    let Some(params) = params else {
        return Gate::Pass;
    };
    let Ok(mut value) = serde_json::from_str::<Value>(params.get()) else {
        // The server reads only the parameters the method declares, so it
        // may accept what does not parse as a whole (a trailing `1e999`, a
        // lone surrogate). Unread is not forwarded.
        return Gate::Invalid(format!("{method}: invalid parameters"));
    };
    let mut rewritten = false;
    let result = match &mut value {
        Value::Array(items) => match (items.get_mut(index), kind) {
            // An omitted block defaults to `latest`; an omitted filter is
            // the method's to reject.
            (None, _) => Ok(()),
            (Some(filter), Kind::Logs) => check_log_filter(filter, bounds, hashes, &mut rewritten),
            (Some(filter), Kind::Traces) => check_trace_filter(filter, bounds, hashes),
            (Some(slot), _) => {
                // `eth_getBlockByHash` and the like take a hash only.
                let hash_only = method.contains("Hash");
                check_ref(slot, hash_only, kind, bounds, hashes, &mut rewritten)
            }
        },
        // No parameters at all.
        Value::Null => Ok(()),
        Value::Object(named) if named.is_empty() => Ok(()),
        // Named parameters would reach the method unchecked: the gate reads
        // blocks by position only.
        Value::Object(_) => Err(Refusal::Unreadable(format!(
            "{method}: named parameters are not supported on a node started from a snapshot; \
             send them by position"
        ))),
        other => Err(Refusal::Unreadable(format!("invalid parameters: {other}"))),
    };
    match result {
        Err(Refusal::Below(requested)) => Gate::Refuse(requested),
        Err(Refusal::Unreadable(message)) => Gate::Invalid(message),
        Ok(()) if rewritten => Gate::Rewrite(value),
        Ok(()) => Gate::Pass,
    }
}

/// The middleware layer: [`SnapshotBounds::at`] on a CP1 node,
/// [`SnapshotBounds::genesis`] on a node synced from genesis.
#[derive(Clone, Debug)]
pub struct Cp1SnapshotLayer {
    bounds: Arc<SnapshotBounds>,
    hashes: SnapshotHashes,
}

impl Cp1SnapshotLayer {
    pub fn new(bounds: SnapshotBounds) -> Self {
        Self {
            bounds: Arc::new(bounds),
            hashes: SnapshotHashes::default(),
        }
    }

    /// Gates requests naming these hashes by their numbers.
    pub fn with_hashes(mut self, hashes: SnapshotHashes) -> Self {
        self.hashes = hashes;
        self
    }
}

impl<S> Layer<S> for Cp1SnapshotLayer {
    type Service = Cp1SnapshotService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        Cp1SnapshotService {
            inner,
            bounds: self.bounds.clone(),
            hashes: self.hashes.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Cp1SnapshotService<S> {
    inner: S,
    bounds: Arc<SnapshotBounds>,
    hashes: SnapshotHashes,
}

/// What [`Cp1SnapshotService::call`] does with a request.
enum Action {
    Answer(MethodResponse),
    Forward(Option<Box<RawValue>>),
}

impl<S> Cp1SnapshotService<S> {
    fn action(&self, request: &Request<'_>) -> Action {
        if request.method == LOWEST_AVAILABLE_BLOCK_METHOD {
            let value = self.bounds.lowest_available_block();
            return Action::Answer(MethodResponse::response(
                request.id.clone().into_owned(),
                ResponsePayload::success(value),
                usize::MAX,
            ));
        }
        let bounds = &*self.bounds;
        if !bounds.is_snapshot() {
            return Action::Forward(None);
        }
        match gate(
            &request.method,
            request.params.as_deref(),
            bounds,
            &self.hashes,
        ) {
            Gate::Pass => Action::Forward(None),
            Gate::Rewrite(params) => match serde_json::value::to_raw_value(&params) {
                Ok(raw) => Action::Forward(Some(raw)),
                Err(_) => Action::Forward(None),
            },
            Gate::Refuse(requested) => Action::Answer(MethodResponse::error(
                request.id.clone().into_owned(),
                bounds.below_error(requested),
            )),
            Gate::Invalid(message) => Action::Answer(MethodResponse::error(
                request.id.clone().into_owned(),
                ErrorObject::owned(
                    jsonrpsee::types::error::INVALID_PARAMS_CODE,
                    message,
                    None::<()>,
                ),
            )),
        }
    }

    fn needs_action(&self, request: &Request<'_>) -> bool {
        !matches!(self.action(request), Action::Forward(None))
    }
}

impl<S> RpcServiceT for Cp1SnapshotService<S>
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
        let inner = self.inner.clone();
        async move {
            match action {
                Action::Answer(response) => response,
                Action::Forward(params) => {
                    if let Some(params) = params {
                        request.params = Some(Cow::Owned(params));
                    }
                    inner.call(request).await
                }
            }
        }
    }

    fn batch<'a>(&self, batch: Batch<'a>) -> impl Future<Output = Self::BatchResponse> + Send + 'a {
        let service = self.clone();
        async move {
            let touched = batch.iter().any(|entry| {
                matches!(entry, Ok(BatchEntry::Call(request)) if service.needs_action(request))
            });
            if !touched {
                return service.inner.batch(batch).await;
            }
            // Entry by entry, in order, through `call`.
            let mut builder = BatchResponseBuilder::new_with_limit(usize::MAX);
            let mut got_notification = false;
            let mut entries = stream::iter(batch);
            while let Some(entry) = entries.next().await {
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

#[cfg(test)]
mod tests;
