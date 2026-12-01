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
//!   requests.
//!
//! Requests by hash are not gated: below H+1 no block is indexed by hash, so
//! they answer as for an unknown block.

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
use std::{borrow::Cow, future::Future, sync::Arc};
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
            Kind::Block | Kind::Logs => self.number,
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

/// What a request reads at its block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Header,
    Block,
    State,
    Logs,
}

/// Where a gated method takes its block: (kind, parameter index).
fn gated(method: &str) -> Option<(Kind, usize)> {
    Some(match method {
        "eth_getHeaderByNumber" | "debug_getRawHeader" => (Kind::Header, 0),
        "eth_getBlockByNumber"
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
        "eth_getLogs" => (Kind::Logs, 0),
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
}

/// A block parameter: a quantity, a tag, or an EIP-1898 object.
enum BlockRef {
    Number(u64),
    Earliest,
    Other,
}

fn block_ref(value: &Value) -> BlockRef {
    let text = match value {
        Value::String(text) => text.as_str(),
        Value::Object(object) => match object.get("blockNumber") {
            Some(Value::String(text)) => text.as_str(),
            _ => return BlockRef::Other,
        },
        _ => return BlockRef::Other,
    };
    if text == "earliest" {
        return BlockRef::Earliest;
    }
    text.strip_prefix("0x")
        .and_then(|hex| u64::from_str_radix(hex, 16).ok())
        .map_or(BlockRef::Other, BlockRef::Number)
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

/// Checks one block reference; maps `earliest` in place.
fn check_ref(
    slot: &mut Value,
    kind: Kind,
    bounds: &SnapshotBounds,
    rewritten: &mut bool,
) -> Result<(), u64> {
    let lowest = bounds.lowest(kind);
    match block_ref(slot) {
        // Genesis is stored for real; its header and block are served.
        BlockRef::Number(0) if matches!(kind, Kind::Header | Kind::Block) => Ok(()),
        BlockRef::Number(n) if n < lowest => Err(n),
        BlockRef::Earliest => {
            set_block(slot, lowest);
            *rewritten = true;
            Ok(())
        }
        _ => Ok(()),
    }
}

fn gate(method: &str, params: Option<&RawValue>, bounds: &SnapshotBounds) -> Gate {
    let Some((kind, index)) = gated(method) else {
        return Gate::Pass;
    };
    let Some(params) = params else {
        return Gate::Pass;
    };
    let Ok(mut value) = serde_json::from_str::<Value>(params.get()) else {
        // Malformed parameters are the method's to reject.
        return Gate::Pass;
    };
    let mut rewritten = false;
    let result = match (&mut value, kind) {
        (Value::Array(items), Kind::Logs) => match items.get_mut(index) {
            Some(Value::Object(filter)) if !filter.contains_key("blockHash") => {
                let mut result = Ok(());
                for field in ["fromBlock", "toBlock"] {
                    if let Some(slot) = filter.get_mut(field) {
                        result = result.and(check_ref(slot, kind, bounds, &mut rewritten));
                    }
                }
                result
            }
            _ => Ok(()),
        },
        (Value::Array(items), _) => match items.get_mut(index) {
            Some(slot) => check_ref(slot, kind, bounds, &mut rewritten),
            // An omitted block defaults to `latest`.
            None => Ok(()),
        },
        _ => Ok(()),
    };
    match result {
        Err(requested) => Gate::Refuse(requested),
        Ok(()) if rewritten => Gate::Rewrite(value),
        Ok(()) => Gate::Pass,
    }
}

/// The middleware layer: [`SnapshotBounds::at`] on a CP1 node,
/// [`SnapshotBounds::genesis`] on a node synced from genesis.
#[derive(Clone, Debug)]
pub struct Cp1SnapshotLayer {
    bounds: Arc<SnapshotBounds>,
}

impl Cp1SnapshotLayer {
    pub fn new(bounds: SnapshotBounds) -> Self {
        Self {
            bounds: Arc::new(bounds),
        }
    }
}

impl<S> Layer<S> for Cp1SnapshotLayer {
    type Service = Cp1SnapshotService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        Cp1SnapshotService {
            inner,
            bounds: self.bounds.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Cp1SnapshotService<S> {
    inner: S,
    bounds: Arc<SnapshotBounds>,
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
        match gate(&request.method, request.params.as_deref(), bounds) {
            Gate::Pass => Action::Forward(None),
            Gate::Rewrite(params) => match serde_json::value::to_raw_value(&params) {
                Ok(raw) => Action::Forward(Some(raw)),
                Err(_) => Action::Forward(None),
            },
            Gate::Refuse(requested) => Action::Answer(MethodResponse::error(
                request.id.clone().into_owned(),
                bounds.below_error(requested),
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
