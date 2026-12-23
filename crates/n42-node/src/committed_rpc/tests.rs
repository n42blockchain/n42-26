//! D1: the execution layer's head is a certified but uncommitted block
//! `B = N + 1`; consensus has committed `N`. Every entry must answer at `N`.

use super::*;
use n42_consensus_service::committed_head::CommittedHead;
use crate::rpc_batch::ConcurrentBatchLayer;
use alloy_primitives::U256;
use jsonrpsee::{
    core::middleware::RpcServiceBuilder,
    server::{Server, ServerHandle},
};
use std::sync::atomic::AtomicU64;

/// The hash of block `number` on the mock chain.
fn h(number: u64) -> B256 {
    B256::from(U256::from(number + 0x1000))
}

/// A canonical chain `0..=best`; `best` is the execution layer's head.
#[derive(Debug, Default)]
struct MockChain {
    best: AtomicU64,
    /// reth's `(safe, finalized)`, once a forkchoice update set them.
    tags: std::sync::Mutex<Option<(u64, u64)>>,
}

impl MockChain {
    fn best(&self) -> u64 {
        self.best.load(Ordering::SeqCst)
    }

    /// reth's reading of a block tag.
    fn resolve(&self, tag: &Value) -> Option<u64> {
        match block_ref(tag) {
            BlockRef::Latest => Some(self.best()),
            BlockRef::Number(number) => Some(number),
            BlockRef::Other => None,
        }
    }
}

impl ChainLookup for MockChain {
    fn number_of(&self, hash: B256) -> Option<u64> {
        (0..=self.best()).find(|number| h(*number) == hash)
    }

    fn hash_of(&self, number: u64) -> Option<B256> {
        (number <= self.best()).then(|| h(number))
    }

    fn best_number(&self) -> Option<u64> {
        Some(self.best())
    }

    fn safe_number(&self) -> Option<u64> {
        self.tags.lock().unwrap().map(|(safe, _)| safe)
    }

    fn finalized_number(&self) -> Option<u64> {
        self.tags.lock().unwrap().map(|(_, finalized)| finalized)
    }
}

fn not_found(number: u64) -> ErrorObjectOwned {
    reth_rpc_eth_types::EthApiError::HeaderNotFound(alloy_rpc_types_eth::BlockId::number(number))
        .into()
}

/// reth, as far as these tests read it: blocks by number and hash, a state
/// read that answers the block it read at, logs (one per block) and an
/// `eth_subscribe` that sends one pending transaction hash.
fn mock_reth(chain: Arc<MockChain>) -> RpcModule<Arc<MockChain>> {
    let mut module = RpcModule::new(chain);
    let block = |chain: &MockChain, number: u64| {
        (number <= chain.best()).then(|| json!({"number": quantity(number), "hash": h(number)}))
    };
    for method in ["eth_getBlockByNumber", "eth_getHeaderByNumber"] {
        module
            .register_method(method, move |params, chain, _| {
                let params: Vec<Value> = params.parse()?;
                let number = chain.resolve(&params[0]).expect("a number or latest");
                Ok::<_, ErrorObjectOwned>(block(chain, number).unwrap_or(Value::Null))
            })
            .unwrap();
    }
    module
        .register_method("eth_getBlockByHash", move |params, chain, _| {
            let params: Vec<Value> = params.parse()?;
            let hash: B256 = serde_json::from_value(params[0].clone()).unwrap();
            let number = chain.number_of(hash);
            Ok::<_, ErrorObjectOwned>(
                number
                    .and_then(|number| block(chain, number))
                    .unwrap_or(Value::Null),
            )
        })
        .unwrap();
    // State reads answer the block number they read at.
    for (method, index) in [
        ("eth_getBalance", 1),
        ("eth_call", 1),
        ("eth_getStorageAt", 2),
    ] {
        module
            .register_method(method, move |params, chain, _| {
                let params: Vec<Value> = params.parse()?;
                let number = params
                    .get(index)
                    .map_or(Some(chain.best()), |tag| chain.resolve(tag));
                match number {
                    Some(number) if number <= chain.best() => Ok(quantity(number)),
                    Some(number) => Err(not_found(number)),
                    None => Ok(Value::Null),
                }
            })
            .unwrap();
    }
    module
        .register_method("eth_getLogs", |params, chain, _| {
            let params: Vec<Value> = params.parse()?;
            let filter = params[0].as_object().cloned().unwrap_or_default();
            let bound = |field: &str| {
                filter
                    .get(field)
                    .map_or(Some(chain.best()), |tag| chain.resolve(tag))
            };
            let (Some(from), Some(to)) = (bound("fromBlock"), bound("toBlock")) else {
                return Ok(json!([]));
            };
            if to > chain.best() {
                return Err(ErrorObject::owned(
                    INVALID_PARAMS_CODE,
                    "beyond head",
                    None::<()>,
                ));
            }
            Ok::<_, ErrorObjectOwned>(json!(
                (from..=to)
                    .map(|number| json!({"blockNumber": quantity(number), "blockHash": h(number)}))
                    .collect::<Vec<_>>()
            ))
        })
        .unwrap();
    module
        .register_method("eth_blockNumber", |_, chain, _| {
            Ok::<_, ErrorObjectOwned>(quantity(chain.best()))
        })
        .unwrap();
    module
        .register_method("eth_uninstallFilter", |_, _, _| {
            Ok::<_, ErrorObjectOwned>(false)
        })
        .unwrap();
    module
        .register_subscription(
            "eth_subscribe",
            "eth_subscription",
            "eth_unsubscribe",
            |_, pending, _, _| async move {
                let sink = pending.accept().await?;
                let message =
                    SubscriptionMessage::new(sink.method_name(), sink.subscription_id(), &"0xabc")
                        .unwrap();
                let _ = sink.send(message).await;
                sink.closed().await;
                Ok(())
            },
        )
        .unwrap();
    module
}

/// N = 10 committed, B = 11 the execution head.
struct D1 {
    chain: Arc<MockChain>,
    head: CommittedHeadHandle,
    tip: CommittedTip,
}

impl D1 {
    fn new() -> Self {
        let chain = Arc::new(MockChain::default());
        chain.best.store(11, Ordering::SeqCst);
        let head = CommittedHeadHandle::default();
        let tip = CommittedTip::new(Some(head.clone()));
        tip.set_chain(chain.clone());
        let d1 = Self { chain, head, tip };
        d1.commit(10);
        d1
    }

    fn commit(&self, number: u64) {
        self.head.publish(CommittedHead {
            hash: h(number),
            view: number,
        });
    }

    fn el_head(&self, number: u64) {
        self.chain.best.store(number, Ordering::SeqCst);
    }

    /// The node's middleware order: pin, batches, resolver.
    async fn server(&self) -> (String, ServerHandle) {
        let server = Server::builder()
            .set_rpc_middleware(
                RpcServiceBuilder::new()
                    .layer(CommittedPinLayer::new(self.tip.clone()))
                    .layer(ConcurrentBatchLayer::default())
                    .layer(CommittedLatestLayer::new(self.tip.clone())),
            )
            .build("127.0.0.1:0")
            .await
            .unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        (url, server.start(mock_reth(self.chain.clone())))
    }
}

async fn post(url: &str, body: Value) -> Value {
    post_text(url, &body.to_string()).await
}

/// Posts `body` as written: for requests `json!` cannot express.
async fn post_text(url: &str, body: &str) -> Value {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let addr = url.trim_start_matches("http://");
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "POST / HTTP/1.1\r\nhost: {addr}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let raw = String::from_utf8(raw).unwrap();
    let (_, body) = raw.split_once("\r\n\r\n").unwrap();
    serde_json::from_str(body).unwrap()
}

fn call(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

/// A request whose parameters are `params` as written.
fn call_text(method: &str, params: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":{params}}}"#)
}

/// Review N1: requests whose parameters the server reads (it stops after
/// the last one the method declares) and `serde_json::Value` does not: a
/// number out of range or a lone surrogate after them. All name a block
/// below the first body of a snapshot at 10, or `latest`.
fn unreadable_requests() -> Vec<(&'static str, String)> {
    let who = "0x0000000000000000000000000000000000000001";
    vec![
        ("eth_getLogs", r#"[{"fromBlock":"0x5"}, 1e999]"#.to_owned()),
        (
            "eth_getLogs",
            r#"[{"fromBlock":"0x5"}, "\ud800"]"#.to_owned(),
        ),
        (
            "eth_newFilter",
            r#"[{"fromBlock":"0x5"}, 1e999]"#.to_owned(),
        ),
        ("trace_filter", r#"[{"fromBlock":"0x5"}, 1e999]"#.to_owned()),
        (
            "eth_getBlockByNumber",
            r#"["0x5", false, 1e999]"#.to_owned(),
        ),
        ("eth_getBalance", format!(r#"["{who}", "0x5", 1e999]"#)),
        (
            "eth_getBlockByHash",
            format!(r#"["{:?}", false, 1e999]"#, h(10)),
        ),
        (
            "eth_getBlockByNumber",
            r#"["latest", false, 1e999]"#.to_owned(),
        ),
    ]
}

/// Every [`unreadable_requests`] row, alone and as a batch entry, is
/// answered "invalid params" and never reaches the backend.
async fn assert_unreadable_requests_are_refused(url: &str) {
    for (method, params) in unreadable_requests() {
        let request = call_text(method, &params);
        let answer = post_text(url, &request).await;
        assert_eq!(
            answer["error"]["code"],
            json!(INVALID_PARAMS_CODE),
            "{method} {params}: {answer}"
        );
        let answer = post_text(url, &format!("[{request}]")).await;
        assert_eq!(
            answer[0]["error"]["code"],
            json!(INVALID_PARAMS_CODE),
            "batch {method} {params}: {answer}"
        );
    }
}

async fn result(url: &str, method: &str, params: Value) -> Value {
    let answer = post(url, call(1, method, params)).await;
    assert!(answer.get("error").is_none(), "{method}: {answer}");
    answer["result"].clone()
}

fn decide(method: &str, params: Value) -> Resolution {
    let raw = serde_json::value::to_raw_value(&params).unwrap();
    resolve(method, Some(&raw), 10)
}

#[test]
fn latest_and_omitted_blocks_resolve_to_the_committed_head() {
    assert_eq!(
        decide("eth_blockNumber", json!([])),
        Resolution::Answer(Ok(json!("0xa")))
    );
    assert_eq!(
        decide("eth_getBlockByNumber", json!(["latest", false])),
        Resolution::Rewrite(json!(["0xa", false]))
    );
    assert_eq!(
        decide("eth_getBalance", json!(["0x01"])),
        Resolution::Rewrite(json!(["0x01", "0xa"]))
    );
    assert_eq!(
        decide("eth_getBalance", json!(["0x01", null])),
        Resolution::Rewrite(json!(["0x01", "0xa"]))
    );
    assert_eq!(
        decide("eth_call", json!([{}, {"blockNumber": "latest"}])),
        Resolution::Rewrite(json!([{}, {"blockNumber": "0xa"}]))
    );
    assert_eq!(
        decide("eth_getStorageAt", json!(["0x01", "0x0"])),
        Resolution::Rewrite(json!(["0x01", "0x0", "0xa"]))
    );
    assert_eq!(
        decide("eth_getProof", json!(["0x01", [], "latest"])),
        Resolution::Rewrite(json!(["0x01", [], "0xa"]))
    );
    assert_eq!(
        decide("eth_feeHistory", json!(["0x4", "latest", []])),
        Resolution::Rewrite(json!(["0x4", "0xa", []]))
    );
    assert_eq!(
        decide("eth_callMany", json!([[]])),
        Resolution::Rewrite(json!([[], {"blockNumber": "0xa"}]))
    );
    assert_eq!(
        decide(
            "debug_traceCallMany",
            json!([[], {"blockNumber": "latest", "transactionIndex": 1}])
        ),
        Resolution::Rewrite(json!([[], {"blockNumber": "0xa", "transactionIndex": 1}]))
    );
    assert_eq!(
        decide("trace_call", json!([{}, ["trace"]])),
        Resolution::Rewrite(json!([{}, ["trace"], "0xa"]))
    );
    // A required block is not invented.
    assert_eq!(decide("eth_getBlockByNumber", json!([])), Resolution::Pass);
    assert_eq!(decide("eth_getAccount", json!(["0x01"])), Resolution::Pass);
}

#[test]
fn other_tags_hashes_and_committed_numbers_pass() {
    for tag in ["pending", "safe", "finalized", "earliest", "0xa", "0x0"] {
        assert_eq!(
            decide("eth_getBlockByNumber", json!([tag, false])),
            Resolution::Pass,
            "{tag}"
        );
        assert_eq!(
            decide("eth_getBalance", json!(["0x01", tag])),
            Resolution::Pass,
            "{tag}"
        );
    }
    assert_eq!(
        decide("eth_getBalance", json!(["0x01", {"blockHash": h(11)}])),
        Resolution::Pass
    );
    assert_eq!(
        decide("eth_getBlockByHash", json!([h(11), false])),
        Resolution::Pass
    );
    assert_eq!(
        decide("eth_getTransactionReceipt", json!([h(1)])),
        Resolution::Pass
    );
    // Requests that read no block never touch the resolver.
    for method in ["eth_sendRawTransaction", "eth_getTransactionReceipt", "eth_chainId"] {
        assert!(!reads_latest(method), "{method}");
    }
    assert!(reads_latest("eth_getBalance") && reads_latest("eth_getFilterChanges"));
}

#[test]
fn a_number_above_the_committed_head_answers_as_a_missing_block() {
    let beyond = |method: &str, params: Value| match decide(method, params) {
        Resolution::Answer(answer) => answer,
        other => panic!("{method}: {other:?}"),
    };
    for method in [
        "eth_getBlockByNumber",
        "eth_getHeaderByNumber",
        "eth_getBlockReceipts",
        "eth_getBlockTransactionCountByNumber",
        "eth_getUncleCountByBlockNumber",
        "eth_getTransactionByBlockNumberAndIndex",
        "trace_block",
    ] {
        assert_eq!(beyond(method, json!(["0xb"])), Ok(Value::Null), "{method}");
    }
    assert_eq!(
        beyond("debug_getRawTransactions", json!(["0xb"])),
        Ok(json!([]))
    );
    let error = beyond("eth_getBalance", json!(["0x01", "0xb"])).unwrap_err();
    assert_eq!(
        (error.code(), error.message()),
        (-32001, "block not found: 0xb")
    );
    let error = beyond("eth_call", json!([{}, {"blockNumber": "0xb"}])).unwrap_err();
    assert_eq!(error.code(), -32001);
    let error = beyond("debug_traceBlockByNumber", json!(["0xb", {}])).unwrap_err();
    assert_eq!(
        (error.code(), error.message()),
        (-32000, "block 0xb not found")
    );
    let error = beyond("eth_feeHistory", json!(["0x1", "0xb", []])).unwrap_err();
    assert_eq!(error.code(), -32602);
}

#[test]
fn log_ranges_end_at_the_committed_head() {
    let filter = |value: Value| {
        let mut filter = value.as_object().cloned().unwrap();
        let range = clamp_range(&mut filter, 10);
        (range, Value::Object(filter))
    };
    assert_eq!(
        filter(json!({})),
        (
            Range::Clamped,
            json!({"fromBlock": "0xa", "toBlock": "0xa"})
        )
    );
    assert_eq!(
        filter(json!({"fromBlock": "0x2", "toBlock": "latest"})),
        (
            Range::Clamped,
            json!({"fromBlock": "0x2", "toBlock": "0xa"})
        )
    );
    assert_eq!(
        filter(json!({"fromBlock": "0x2", "toBlock": "0xb"})),
        (
            Range::Clamped,
            json!({"fromBlock": "0x2", "toBlock": "0xa"})
        )
    );
    assert_eq!(filter(json!({"fromBlock": "0xb"})).0, Range::Empty);
    assert_eq!(
        filter(json!({"fromBlock": "0x2", "toBlock": "0x5"})).0,
        Range::Unchanged
    );
    assert_eq!(filter(json!({"blockHash": h(11)})).0, Range::Unchanged);
    assert_eq!(filter(json!({"fromBlock": "pending"})).0, Range::Unchanged);
    assert_eq!(
        filter(json!({"fromBlock": "0x2", "toBlock": "safe"})),
        (
            Range::Unchanged,
            json!({"fromBlock": "0x2", "toBlock": "safe"})
        )
    );
}

#[test]
fn the_resolver_never_moves_back_and_passes_through_without_a_head() {
    let d1 = D1::new();
    assert_eq!(d1.tip.latest(), Some(10));
    d1.commit(9);
    assert_eq!(d1.tip.latest(), Some(10), "a lower head is not taken");
    // A head the chain does not know yet keeps the last one.
    d1.head.publish(CommittedHead {
        hash: B256::repeat_byte(0xee),
        view: 99,
    });
    assert_eq!(d1.tip.latest(), Some(10));

    assert_eq!(CommittedTip::default().latest(), None, "detached");
    let unpublished = CommittedTip::new(Some(CommittedHeadHandle::default()));
    unpublished.set_chain(d1.chain.clone());
    assert_eq!(unpublished.latest(), None, "nothing committed yet");
}

/// A commit is published ahead of its forkchoice update. A request in between
/// names the block before it, not the one of the last request, which can lie
/// many blocks back.
#[test]
fn between_a_commit_and_its_forkchoice_update_latest_is_the_block_before() {
    let d1 = D1::new();
    assert_eq!(d1.tip.latest(), Some(10));
    // Nobody asks while 11 to 90 commit and become canonical.
    d1.el_head(90);
    for number in 11..=90 {
        d1.commit(number);
    }
    // 91 is committed, its forkchoice update is still to come.
    d1.commit(91);
    assert_eq!(d1.tip.latest(), Some(90));
    d1.commit(92);
    assert_eq!(d1.tip.latest(), Some(90));
    d1.el_head(92);
    assert_eq!(d1.tip.latest(), Some(92));

    // The first request ever, in the same gap.
    let first = CommittedTip::new(Some(d1.head.clone()));
    first.set_chain(d1.chain.clone());
    d1.commit(93);
    assert_eq!(first.latest(), Some(92));
}

/// (c) every covered entry answers at N while the execution head is B; the
/// next commit advances them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_entry_answers_at_the_committed_head_until_the_next_commit() {
    let d1 = D1::new();
    let (url, _server) = d1.server().await;
    let account = "0x0000000000000000000000000000000000000001";

    assert_eq!(
        result(&url, "eth_blockNumber", json!([])).await,
        json!("0xa")
    );
    assert_eq!(
        result(&url, "eth_getBlockByNumber", json!(["latest", false])).await["hash"],
        json!(h(10))
    );
    assert_eq!(
        result(&url, "eth_getHeaderByNumber", json!(["latest"])).await["number"],
        json!("0xa")
    );
    // B is not reachable by number, but by hash as before.
    assert_eq!(
        result(&url, "eth_getBlockByNumber", json!(["0xb", false])).await,
        Value::Null
    );
    assert_eq!(
        result(&url, "eth_getBlockByHash", json!([h(11), false])).await["number"],
        json!("0xb")
    );
    for params in [
        json!([account]),
        json!([account, "latest"]),
        json!([account, null]),
    ] {
        assert_eq!(result(&url, "eth_getBalance", params).await, json!("0xa"));
    }
    assert_eq!(result(&url, "eth_call", json!([{}])).await, json!("0xa"));
    assert_eq!(
        result(&url, "eth_getStorageAt", json!([account, "0x0"])).await,
        json!("0xa")
    );
    let beyond = post(&url, call(1, "eth_getBalance", json!([account, "0xb"]))).await;
    assert_eq!(beyond["error"]["code"], json!(-32001));
    // Logs: by default and with a later bound, nothing above N.
    let logs = result(&url, "eth_getLogs", json!([{}])).await;
    assert_eq!(logs, json!([{"blockNumber": "0xa", "blockHash": h(10)}]));
    let logs = result(
        &url,
        "eth_getLogs",
        json!([{"fromBlock": "0x9", "toBlock": "0xb"}]),
    )
    .await;
    assert_eq!(logs.as_array().unwrap().len(), 2);
    assert_eq!(logs[1]["blockNumber"], json!("0xa"));
    assert_eq!(
        result(&url, "eth_getLogs", json!([{"fromBlock": "0xb"}])).await,
        json!([])
    );

    // One batch, one latest.
    let batch = post(
        &url,
        json!([
            call(1, "eth_blockNumber", json!([])),
            call(2, "eth_getBlockByNumber", json!(["latest", false])),
            call(3, "eth_getBalance", json!([account])),
        ]),
    )
    .await;
    let by_id = |id: u64| {
        batch
            .as_array()
            .unwrap()
            .iter()
            .find(|answer| answer["id"] == json!(id))
            .unwrap()["result"]
            .clone()
    };
    assert_eq!(by_id(1), json!("0xa"));
    assert_eq!(by_id(2)["number"], json!("0xa"));
    assert_eq!(by_id(3), json!("0xa"));

    // B commits; its child B' becomes the execution head.
    d1.el_head(12);
    d1.commit(11);
    assert_eq!(
        result(&url, "eth_blockNumber", json!([])).await,
        json!("0xb")
    );
    assert_eq!(
        result(&url, "eth_getBlockByNumber", json!(["latest", false])).await["hash"],
        json!(h(11))
    );
    assert_eq!(
        result(&url, "eth_getBlockByNumber", json!(["0xc", false])).await,
        Value::Null
    );
    assert_eq!(
        result(&url, "eth_getBalance", json!([account])).await,
        json!("0xb")
    );
    let logs = result(&url, "eth_getLogs", json!([{}])).await;
    assert_eq!(logs, json!([{"blockNumber": "0xb", "blockHash": h(11)}]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_committed_head_requests_pass_through() {
    let chain = Arc::new(MockChain::default());
    chain.best.store(11, Ordering::SeqCst);
    let tip = CommittedTip::default();
    let server = Server::builder()
        .set_rpc_middleware(RpcServiceBuilder::new().layer(CommittedLatestLayer::new(tip)))
        .build("127.0.0.1:0")
        .await
        .unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let _handle = server.start(mock_reth(chain));
    assert_eq!(
        result(&url, "eth_getBlockByNumber", json!(["latest", false])).await["number"],
        json!("0xb")
    );
}

/// Filters are polled up to N; a commit of several blocks gives each once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filters_poll_up_to_the_committed_head() {
    let d1 = D1::new();
    let (url, _server) = d1.server().await;

    let blocks = result(&url, "eth_newBlockFilter", json!([])).await;
    let logs = result(&url, "eth_newFilter", json!([{}])).await;
    let pinned = result(&url, "eth_newFilter", json!([{"fromBlock": "0x9"}])).await;
    // As reth: the first poll includes the head at install (N, never B).
    assert_eq!(
        result(&url, "eth_getFilterChanges", json!([blocks])).await,
        json!([h(10)])
    );
    assert_eq!(
        result(&url, "eth_getFilterChanges", json!([logs])).await,
        json!([{"blockNumber": "0xa", "blockHash": h(10)}])
    );
    // B stays the execution head: nothing new.
    assert_eq!(
        result(&url, "eth_getFilterChanges", json!([blocks])).await,
        json!([])
    );
    assert_eq!(
        result(&url, "eth_getFilterChanges", json!([logs])).await,
        json!([])
    );
    // A commit of three blocks at once.
    d1.el_head(14);
    d1.commit(13);
    assert_eq!(
        result(&url, "eth_getFilterChanges", json!([blocks])).await,
        json!([h(11), h(12), h(13)])
    );
    let changes = result(&url, "eth_getFilterChanges", json!([logs])).await;
    let numbers: Vec<_> = changes
        .as_array()
        .unwrap()
        .iter()
        .map(|log| log["blockNumber"].clone())
        .collect();
    assert_eq!(numbers, vec![json!("0xb"), json!("0xc"), json!("0xd")]);
    // An explicit fromBlock, as reth, bounds every poll; never above N.
    let all = result(&url, "eth_getFilterLogs", json!([pinned])).await;
    assert_eq!(
        all.as_array().unwrap().last().unwrap()["blockNumber"],
        json!("0xd")
    );
    assert_eq!(all.as_array().unwrap().len(), 5);

    assert_eq!(
        result(&url, "eth_uninstallFilter", json!([logs])).await,
        json!(true)
    );
    // Gone here: reth answers for it.
    assert_eq!(
        result(&url, "eth_uninstallFilter", json!([logs])).await,
        json!(false)
    );
    let invalid = post(&url, call(1, "eth_newFilter", json!([{"address": 5}]))).await;
    assert_eq!(invalid["error"]["code"], json!(INVALID_PARAMS_CODE));
}

async fn next_item(subscription: &mut jsonrpsee::core::server::Subscription) -> Option<Value> {
    item_within(subscription, Duration::from_millis(300)).await
}

/// An item that must come: the feed looks again up to a second later.
async fn sure_item(subscription: &mut jsonrpsee::core::server::Subscription) -> Value {
    item_within(subscription, Duration::from_secs(10))
        .await
        .unwrap()
}

async fn item_within(
    subscription: &mut jsonrpsee::core::server::Subscription,
    wait: Duration,
) -> Option<Value> {
    tokio::time::timeout(wait, subscription.next::<Value>())
        .await
        .ok()
        .flatten()
        .map(|item| item.unwrap().0)
}

/// (c) newHeads never emits an uncommitted block and never one twice; a
/// commit that jumps several blocks emits each once, in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_heads_follow_the_committed_head_only() {
    let d1 = D1::new();
    let module = d1.tip.pubsub_module(mock_reth(d1.chain.clone()).into());
    let mut heads = module
        .subscribe_unbounded("eth_subscribe", ["newHeads"])
        .await
        .unwrap();
    let mut logs = module
        .subscribe_unbounded(
            "eth_subscribe",
            vec![json!("logs"), json!({"fromBlock": "0x0", "address": []})],
        )
        .await
        .unwrap();

    // B (11) is the execution head; nothing is committed after 10.
    assert_eq!(
        next_item(&mut heads).await,
        None,
        "the uncommitted B is not emitted"
    );
    assert_eq!(next_item(&mut logs).await, None);

    // B commits; its child becomes the execution head.
    d1.el_head(12);
    d1.commit(11);
    assert_eq!(next_item(&mut heads).await.unwrap()["hash"], json!(h(11)));
    assert_eq!(
        next_item(&mut logs).await.unwrap()["blockNumber"],
        json!("0xb")
    );
    assert_eq!(next_item(&mut heads).await, None, "12 is not committed");

    // The same head again, then a jump of three.
    d1.commit(11);
    d1.el_head(15);
    d1.commit(14);
    let mut numbers = Vec::new();
    while let Some(header) = next_item(&mut heads).await {
        numbers.push(header["number"].clone());
    }
    assert_eq!(numbers, vec![json!("0xc"), json!("0xd"), json!("0xe")]);
    let mut numbers = Vec::new();
    while let Some(log) = next_item(&mut logs).await {
        numbers.push(log["blockNumber"].clone());
    }
    assert_eq!(numbers, vec![json!("0xc"), json!("0xd"), json!("0xe")]);
}

/// A head is published ahead of its forkchoice update. The subscriber gets
/// it when that is done, not with the next commit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_heads_do_not_wait_for_the_next_commit() {
    let d1 = D1::new();
    let module = d1.tip.pubsub_module(mock_reth(d1.chain.clone()).into());
    let mut heads = module
        .subscribe_unbounded("eth_subscribe", ["newHeads"])
        .await
        .unwrap();
    d1.commit(12);
    assert_eq!(next_item(&mut heads).await, None, "12 is not canonical yet");
    d1.el_head(12);
    assert_eq!(sure_item(&mut heads).await["hash"], json!(h(11)));
    assert_eq!(sure_item(&mut heads).await["hash"], json!(h(12)));
    assert_eq!(next_item(&mut heads).await, None);
}

/// A subscription that starts between a commit and its forkchoice update.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_heads_started_before_the_forkchoice_update_get_that_block() {
    let d1 = D1::new();
    let module = d1.tip.pubsub_module(mock_reth(d1.chain.clone()).into());
    d1.commit(12);
    let mut heads = module
        .subscribe_unbounded("eth_subscribe", ["newHeads"])
        .await
        .unwrap();
    d1.el_head(12);
    let mut last = Some(sure_item(&mut heads).await["hash"].clone());
    while let Some(head) = next_item(&mut heads).await {
        last = Some(head["hash"].clone());
    }
    assert_eq!(last, Some(json!(h(12))));
}

/// A canonical head below the one `latest` names is no reason to look again:
/// a feed that waited for it would never stop.
#[test]
fn a_published_head_below_latest_is_not_waited_for() {
    let d1 = D1::new();
    d1.commit(12);
    assert!(!d1.tip.published_head_is_canonical());
    d1.el_head(12);
    assert_eq!(d1.tip.latest(), Some(12));
    d1.commit(11);
    assert_eq!(d1.tip.latest(), Some(12));
    assert!(d1.tip.published_head_is_canonical());
}

/// A log without topics reaches a subscriber with an empty list, not `null`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subscribed_log_without_topics_keeps_its_empty_list() {
    let d1 = D1::new();
    let mut eth = RpcModule::new(());
    eth.register_method("eth_getLogs", |_, _, _| {
        json!([{"blockNumber": "0xb", "topics": []}])
    })
    .unwrap();
    let module = d1.tip.pubsub_module(eth.into());
    let mut logs = module
        .subscribe_unbounded("eth_subscribe", ["logs"])
        .await
        .unwrap();
    d1.commit(11);
    assert_eq!(
        next_item(&mut logs).await,
        Some(json!({"blockNumber": "0xb", "topics": []}))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_subscriptions_are_reths() {
    let d1 = D1::new();
    let module = d1.tip.pubsub_module(mock_reth(d1.chain.clone()).into());
    let mut pending = module
        .subscribe_unbounded("eth_subscribe", ["newPendingTransactions"])
        .await
        .unwrap();
    assert_eq!(next_item(&mut pending).await, Some(json!("0xabc")));
    // Without a committed head newHeads is reth's too.
    let detached = CommittedTip::default().pubsub_module(mock_reth(d1.chain.clone()).into());
    let mut heads = detached
        .subscribe_unbounded("eth_subscribe", ["newHeads"])
        .await
        .unwrap();
    assert_eq!(next_item(&mut heads).await, Some(json!("0xabc")));
    let invalid = module
        .subscribe_unbounded("eth_subscribe", vec![json!("logs"), json!({"address": 5})])
        .await;
    assert!(invalid.is_err());
}

/// Cold start: reth restarts with the persisted, uncommitted B as its head
/// and the orchestrator publishes the CommitQC's block N
/// (`publish_startup_committed_head`): latest answers N, and B only once
/// committed. Before anything is published, latest is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_on_a_persisted_uncommitted_head_answers_the_committed_block() {
    let chain = Arc::new(MockChain::default());
    chain.best.store(11, Ordering::SeqCst);
    let head = CommittedHeadHandle::default();
    let tip = CommittedTip::new(Some(head.clone()));
    tip.set_chain(chain.clone());
    let d1 = D1 { chain, head, tip };
    let (url, _server) = d1.server().await;
    let refused = post(&url, call(1, "eth_blockNumber", json!([]))).await;
    assert_eq!(
        refused["error"]["code"],
        json!(LATEST_UNAVAILABLE_CODE),
        "before start-up decides, reth's head B is not served"
    );
    d1.commit(10);
    assert_eq!(result(&url, "eth_blockNumber", json!([])).await, json!("0xa"));
    assert_eq!(
        result(&url, "eth_getBlockByNumber", json!(["latest", false])).await["hash"],
        json!(h(10))
    );
    assert_eq!(result(&url, "eth_getBlockByNumber", json!(["0xb", false])).await, Value::Null);
    d1.commit(11);
    assert_eq!(result(&url, "eth_blockNumber", json!([])).await, json!("0xb"));
}

/// An attached tip whose start-up has not decided; reth's head is B = 11.
fn undecided() -> D1 {
    let chain = Arc::new(MockChain::default());
    chain.best.store(11, Ordering::SeqCst);
    let head = CommittedHeadHandle::default();
    let tip = CommittedTip::new(Some(head.clone()));
    tip.set_chain(chain.clone());
    D1 { chain, head, tip }
}

fn assert_unavailable(answer: &Value, what: &str) {
    assert_eq!(answer["error"]["code"], json!(LATEST_UNAVAILABLE_CODE), "{what}: {answer}");
    assert_eq!(answer["error"]["message"], json!(LATEST_UNAVAILABLE_MESSAGE), "{what}");
    assert_eq!(answer["error"]["data"], json!({"retryable": true}), "{what}");
}

/// Before start-up decides, every latest-class request gets the retryable
/// error; numbers and hashes pass; after a publish latest is N.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn before_the_startup_decision_latest_requests_are_refused_retryably() {
    let d1 = undecided();
    assert_eq!(d1.tip.resolve_latest(), Latest::Unknown);
    let (url, _server) = d1.server().await;
    let account = "0x0000000000000000000000000000000000000001";
    for (method, params) in [
        ("eth_blockNumber", json!([])),
        ("eth_getBlockByNumber", json!(["latest", false])),
        ("eth_getHeaderByNumber", json!(["latest"])),
        ("eth_getBalance", json!([account, null])),
        ("eth_getBalance", json!([account])),
        ("eth_call", json!([{}, {"blockNumber": "latest"}])),
        ("eth_getStorageAt", json!([account, "0x0", "latest"])),
        ("eth_getLogs", json!([{}])),
        ("eth_getLogs", json!([{"fromBlock": "0x1"}])),
        ("eth_newFilter", json!([{}])),
        ("eth_newBlockFilter", json!([])),
        ("eth_getFilterChanges", json!(["0x01"])),
        ("eth_getFilterLogs", json!(["0x01"])),
    ] {
        let answer = post(&url, call(1, method, params.clone())).await;
        assert_unavailable(&answer, &format!("{method} {params}"));
    }
    // Numbers and hashes pass through as before.
    assert_eq!(
        result(&url, "eth_getBlockByNumber", json!(["0xa", false])).await["hash"],
        json!(h(10))
    );
    assert_eq!(result(&url, "eth_getBalance", json!([account, "0x9"])).await, json!("0x9"));
    assert_eq!(
        result(&url, "eth_getBlockByHash", json!([h(10), false])).await["number"],
        json!("0xa")
    );
    assert_eq!(
        result(&url, "eth_getLogs", json!([{"fromBlock": "0x9", "toBlock": "0xa"}])).await
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(result(&url, "eth_uninstallFilter", json!(["0x01"])).await, json!(false));
    // A batch is refused entry by entry.
    let batch = post(
        &url,
        json!([call(1, "eth_blockNumber", json!([])), call(2, "eth_getBlockByNumber", json!(["0xa", false]))]),
    )
    .await;
    let answers = batch.as_array().unwrap();
    let by_id = |id: u64| answers.iter().find(|answer| answer["id"] == json!(id)).unwrap();
    assert_unavailable(by_id(1), "batched eth_blockNumber");
    assert_eq!(by_id(2)["result"]["number"], json!("0xa"));

    // A published head reth does not know yet is still unknown.
    d1.head.publish(CommittedHead {
        hash: B256::repeat_byte(0xee),
        view: 1,
    });
    assert_unavailable(&post(&url, call(1, "eth_blockNumber", json!([]))).await, "unresolved head");

    d1.commit(10);
    assert_eq!(result(&url, "eth_blockNumber", json!([])).await, json!("0xa"));
    assert_eq!(
        result(&url, "eth_getBlockByNumber", json!(["latest", false])).await["hash"],
        json!(h(10))
    );
}

/// An explicit pass-through decision serves reth's answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_an_explicit_pass_through_decision_requests_pass_through() {
    let d1 = undecided();
    d1.head.pass_through();
    assert_eq!(d1.tip.resolve_latest(), Latest::PassThrough);
    let (url, _server) = d1.server().await;
    assert_eq!(result(&url, "eth_blockNumber", json!([])).await, json!("0xb"));
    assert_eq!(
        result(&url, "eth_getBlockByNumber", json!(["latest", false])).await["number"],
        json!("0xb")
    );
    // The first commit ends it.
    d1.commit(10);
    assert_eq!(result(&url, "eth_blockNumber", json!([])).await, json!("0xa"));
}

/// newHeads and logs subscriptions before the decision get the retryable
/// error; after a publish they follow the committed head; other kinds are
/// reth's throughout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscriptions_before_the_startup_decision_are_refused() {
    let d1 = undecided();
    let module = d1.tip.pubsub_module(mock_reth(d1.chain.clone()).into());
    for params in [vec![json!("newHeads")], vec![json!("logs"), json!({})]] {
        let refused = module.subscribe_unbounded("eth_subscribe", params).await;
        match refused {
            Err(jsonrpsee::core::server::MethodsError::JsonRpc(error)) => {
                assert_eq!(error.code(), LATEST_UNAVAILABLE_CODE);
                assert_eq!(error.message(), LATEST_UNAVAILABLE_MESSAGE);
            }
            other => panic!("expected the retryable error, got {:?}", other.map(|_| ())),
        }
    }
    let mut pending = module
        .subscribe_unbounded("eth_subscribe", ["newPendingTransactions"])
        .await
        .unwrap();
    assert_eq!(next_item(&mut pending).await, Some(json!("0xabc")));

    d1.commit(10);
    let mut heads = module.subscribe_unbounded("eth_subscribe", ["newHeads"]).await.unwrap();
    assert_eq!(next_item(&mut heads).await, None, "B is not emitted");
    d1.commit(11);
    assert_eq!(next_item(&mut heads).await.unwrap()["hash"], json!(h(11)));
}

/// A CP1 bundle start at the pivot P = 10 (mxv1: P = 162): the datadir holds
/// header P and the state after P, not P's body or receipts. Before the first
/// block above P commits, `latest = P`: the block number, headers and state
/// answer at P; a block, its receipts or its logs at P fail with `-32010`,
/// by number and by hash, so no placeholder body is ever served.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cp1_start_answers_latest_at_the_pivot_without_its_body() {
    use crate::cp1_rpc::{BELOW_SNAPSHOT_CODE, Cp1SnapshotLayer, SnapshotBounds, SnapshotHashes};
    const P: u64 = 10;
    let chain = Arc::new(MockChain::default());
    chain.best.store(P, Ordering::SeqCst);
    let head = CommittedHeadHandle::default();
    let tip = CommittedTip::new(Some(head.clone()));
    tip.set_chain(chain.clone());
    // The init stores safe = finalized = P (PR-A).
    *chain.tags.lock().unwrap() = Some((P, P));
    tip.set_snapshot_pivot(P);
    let d1 = D1 { chain, head, tip };
    d1.commit(P);
    let bounds = SnapshotBounds::at(P, h(P + 1));
    let hashes = SnapshotHashes::default();
    assert!(hashes.fill((bounds.headers_from..=P).map(|number| (h(number), number))));
    // The node's middleware order, CP1 innermost.
    let server = Server::builder()
        .set_rpc_middleware(
            RpcServiceBuilder::new()
                .layer(CommittedPinLayer::new(d1.tip.clone()))
                .layer(ConcurrentBatchLayer::default())
                .layer(CommittedLatestLayer::new(d1.tip.clone()))
                .layer(Cp1SnapshotLayer::new(bounds).with_hashes(hashes)),
        )
        .build("127.0.0.1:0")
        .await
        .unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let _server = server.start(mock_reth(d1.chain.clone()));

    let who = "0x0000000000000000000000000000000000000001";
    assert_eq!(
        result(&url, "eth_blockNumber", json!([])).await,
        json!("0xa")
    );
    assert_eq!(
        result(&url, "eth_getHeaderByNumber", json!(["latest"])).await["hash"],
        json!(h(P))
    );
    assert_eq!(
        result(&url, "eth_getBalance", json!([who, "latest"])).await,
        json!("0xa")
    );
    assert_eq!(
        result(&url, "eth_getBalance", json!([who])).await,
        json!("0xa")
    );
    assert_eq!(
        result(&url, "eth_getStorageAt", json!([who, "0x0", "latest"])).await,
        json!("0xa")
    );
    assert_eq!(
        result(&url, "eth_call", json!([{"to": who}])).await,
        json!("0xa")
    );
    result(&url, "eth_getBalance", json!([who, {"blockHash": h(P)}])).await;
    // At N = P the tags name P, as at genesis: P - 1 has no state.
    for tag in ["safe", "finalized"] {
        assert_eq!(
            result(&url, "eth_getHeaderByNumber", json!([tag])).await["number"],
            json!("0xa"),
            "{tag} at N = P"
        );
        assert_eq!(
            result(&url, "eth_getBalance", json!([who, tag])).await,
            json!("0xa"),
            "{tag} state at N = P"
        );
    }

    let below = |answer: &Value, what: &str| {
        assert_eq!(
            answer["error"]["code"],
            json!(BELOW_SNAPSHOT_CODE),
            "{what}: {answer}"
        );
        assert_eq!(answer["error"]["data"]["requested"], json!("0xa"), "{what}");
        assert_eq!(
            answer["error"]["data"]["lowestAvailableBlock"],
            json!("0xb"),
            "{what}"
        );
    };
    for (what, method, params) in [
        (
            "block at latest",
            "eth_getBlockByNumber",
            json!(["latest", false]),
        ),
        ("block at P", "eth_getBlockByNumber", json!(["0xa", true])),
        ("block P by hash", "eth_getBlockByHash", json!([h(P), true])),
        ("logs at latest", "eth_getLogs", json!([{}])),
        (
            "logs of P by hash",
            "eth_getLogs",
            json!([{"blockHash": h(P)}]),
        ),
    ] {
        below(&post(&url, call(1, method, params)).await, what);
    }
    // Ranges that start below the first body are refused, never answered in
    // part. With a committed head the log filter is kept by the committed
    // layer, so the refusal comes when the filter is read; `trace_filter`
    // is refused at once.
    let filter = result(&url, "eth_newFilter", json!([{"fromBlock": "0x5"}])).await;
    for (what, method, params) in [
        ("filter logs", "eth_getFilterLogs", json!([filter])),
        ("filter changes", "eth_getFilterChanges", json!([filter])),
        ("trace filter", "trace_filter", json!([{"fromBlock": "0x5"}])),
        (
            "trace filter range",
            "trace_filter",
            json!([{"fromBlock": "0x5", "toBlock": "0xa"}]),
        ),
    ] {
        let answer = post(&url, call(1, method, params)).await;
        assert_eq!(
            answer["error"]["code"],
            json!(BELOW_SNAPSHOT_CODE),
            "{what}: {answer}"
        );
        assert_eq!(answer["error"]["data"]["requested"], json!("0x5"), "{what}");
    }

    // The spellings the server reads as a block below the first body are
    // refused like the canonical one (review M1).
    let padded = format!("0x{:064x}", 5);
    for from in ["0X5", padded.as_str()] {
        let filter = result(&url, "eth_newFilter", json!([{"fromBlock": from}])).await;
        for (method, params) in [
            ("eth_getFilterLogs", json!([filter])),
            ("eth_getLogs", json!([{"fromBlock": from}])),
        ] {
            let answer = post(&url, call(1, method, params)).await;
            assert_eq!(
                answer["error"]["code"],
                json!(BELOW_SNAPSHOT_CODE),
                "{method} {from}: {answer}"
            );
            assert_eq!(answer["error"]["data"]["requested"], json!("0x5"), "{from}");
        }
    }
    for from in ["Earliest", "EARLIEST"] {
        let filter = result(&url, "eth_newFilter", json!([{"fromBlock": from}])).await;
        for (method, params) in [
            ("eth_getFilterLogs", json!([filter])),
            ("eth_getLogs", json!([{"fromBlock": from}])),
        ] {
            let answer = post(&url, call(1, method, params)).await;
            assert_eq!(
                answer["error"]["code"],
                json!(BELOW_SNAPSHOT_CODE),
                "{method} {from}: {answer}"
            );
        }
    }
    for from in ["0X5", "0x_5", "0o5", "0b101", "5_"] {
        let answer = post(&url, call(1, "trace_filter", json!([{"fromBlock": from}]))).await;
        assert_eq!(
            answer["error"]["code"],
            json!(BELOW_SNAPSHOT_CODE),
            "trace_filter {from}: {answer}"
        );
    }
    // Named parameters are refused, never forwarded unchecked (review M2).
    for (method, params) in [
        ("eth_newFilter", json!({"filter": {"fromBlock": "0x5"}})),
        ("eth_getLogs", json!({"filter": {"fromBlock": "0x5"}})),
        ("trace_filter", json!({"filter": {"fromBlock": "0x5"}})),
        (
            "eth_getBalance",
            json!({"address": who, "block_number": "0x5"}),
        ),
    ] {
        let answer = post(&url, call(1, method, params)).await;
        assert_eq!(
            answer["error"]["code"],
            json!(INVALID_PARAMS_CODE),
            "{method}: {answer}"
        );
    }
    // A filter installed at N = P starts at the first block with a body:
    // its first poll is empty, not refused (review M3). `fromBlock: latest`
    // is the same filter (review N6).
    let early = result(&url, "eth_newFilter", json!([{}])).await;
    let early_latest = result(&url, "eth_newFilter", json!([{"fromBlock": "latest"}])).await;
    let early_cased = result(&url, "eth_newFilter", json!([{"fromBlock": "Latest"}])).await;
    for filter in [&early, &early_latest, &early_cased] {
        assert_eq!(
            result(&url, "eth_getFilterChanges", json!([filter])).await,
            json!([])
        );
    }
    // Parameters that do not parse as a whole (review N1).
    assert_unreadable_requests_are_refused(&url).await;
    // A null hash is an open range, and `trace_filter` ignores its hash:
    // both read the pivot and are refused like `[{}]` (review R1).
    for (method, params) in [
        ("eth_getLogs", json!([{"blockHash": null}])),
        (
            "eth_getLogs",
            json!([{"blockHash": null, "fromBlock": "latest"}]),
        ),
        ("trace_filter", json!([{"blockHash": null}])),
        ("trace_filter", json!([{"blockHash": h(P + 1)}])),
        (
            "trace_filter",
            json!([{"blockHash": h(P + 1), "toBlock": "0xb"}]),
        ),
    ] {
        below(
            &post(&url, call(1, method, params.clone())).await,
            &format!("{method} {params}"),
        );
    }
    let null_hash = result(&url, "eth_newFilter", json!([{"blockHash": null}])).await;
    assert_eq!(
        result(&url, "eth_getFilterChanges", json!([null_hash])).await,
        json!([])
    );
    below(
        &post(&url, call(1, "eth_getFilterLogs", json!([null_hash]))).await,
        "filter logs of a null-hash filter",
    );
    // Tags in any case are the committed head, here the pivot, whose body
    // is a placeholder (review N2).
    for (method, params) in [
        ("eth_getBlockByNumber", json!(["Latest", false])),
        ("eth_getBlockByNumber", json!(["LATEST", true])),
        ("eth_getBlockReceipts", json!(["Latest"])),
        ("eth_getBlockReceipts", json!([{"blockNumber": "LATEST"}])),
        (
            "eth_getLogs",
            json!([{"fromBlock": "Latest", "toBlock": "Latest"}]),
        ),
        ("eth_getLogs", json!([{"toBlock": "LATEST"}])),
    ] {
        below(
            &post(&url, call(1, method, params.clone())).await,
            &format!("{method} {params}"),
        );
    }

    let ancestor = post(
        &url,
        call(1, "eth_getBlockByHash", json!([h(P - 1), false])),
    )
    .await;
    assert_eq!(
        ancestor["error"]["code"],
        json!(BELOW_SNAPSHOT_CODE),
        "{ancestor}"
    );

    // P + 1 executes and commits: its block is real and served. reth's
    // forkchoice may already have moved the tags to P + 1 (out of order);
    // safe and finalized answer P = N - 1.
    d1.el_head(P + 1);
    *d1.chain.tags.lock().unwrap() = Some((P + 1, P + 1));
    d1.commit(P + 1);
    for tag in ["safe", "finalized"] {
        assert_eq!(
            result(&url, "eth_getHeaderByNumber", json!([tag])).await["number"],
            json!("0xa"),
            "{tag} at N = P + 1"
        );
        assert_eq!(
            result(&url, "eth_getBalance", json!([who, tag])).await,
            json!("0xa"),
            "{tag} state at N = P + 1"
        );
    }
    assert_eq!(
        result(&url, "eth_blockNumber", json!([])).await,
        json!("0xb")
    );
    assert_eq!(
        result(&url, "eth_getBlockByNumber", json!(["latest", false])).await["hash"],
        json!(h(P + 1))
    );
    assert_eq!(
        result(&url, "eth_getBlockByHash", json!([h(P + 1), false])).await["number"],
        json!("0xb")
    );
    below(
        &post(&url, call(1, "eth_getBlockByNumber", json!(["0xa", false]))).await,
        "P stays below the first body",
    );
    // The filter installed at N = P receives P + 1, and P + 2 after it.
    for filter in [&early, &early_latest, &early_cased] {
        assert_eq!(
            result(&url, "eth_getFilterChanges", json!([filter])).await,
            json!([{"blockNumber": "0xb", "blockHash": h(P + 1)}])
        );
    }
    d1.el_head(P + 2);
    d1.commit(P + 2);
    assert_eq!(
        result(&url, "eth_getFilterChanges", json!([early])).await,
        json!([{"blockNumber": "0xc", "blockHash": h(P + 2)}])
    );
}

/// Review N2: the layer reads tags and numbers as the server does. On a
/// validator past its start (N = 10, reth's head B = 11) no spelling of
/// `latest`, `safe` or a number above N reaches reth as its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tags_and_numbers_are_read_in_every_spelling_the_server_accepts() {
    let who = "0x0000000000000000000000000000000000000001";
    for tag in ["Latest", "LATEST", "lAtEsT"] {
        assert_eq!(
            decide("eth_getBlockByNumber", json!([tag, false])),
            Resolution::Rewrite(json!(["0xa", false])),
            "{tag}"
        );
        assert_eq!(
            decide("eth_getBalance", json!([who, tag])),
            Resolution::Rewrite(json!([who, "0xa"])),
            "{tag}"
        );
        assert_eq!(
            decide("eth_getBalance", json!([who, {"blockNumber": tag}])),
            Resolution::Rewrite(json!([who, {"blockNumber": "0xa"}])),
            "{tag}"
        );
        assert_eq!(
            decide("eth_getBlockReceipts", json!([{"blockNumber": tag}])),
            Resolution::Rewrite(json!([{"blockNumber": "0xa"}])),
            "{tag}"
        );
        assert_eq!(
            decide("eth_getLogs", json!([{"fromBlock": tag, "toBlock": tag}])),
            Resolution::Rewrite(json!([{"fromBlock": "0xa", "toBlock": "0xa"}])),
            "{tag}"
        );
    }
    // A number above N in a spelling the old parser did not read.
    let padded = format!("0x{:064x}", 11);
    for number in ["0XB", "0x0B", padded.as_str()] {
        assert_eq!(
            decide("eth_getBlockByNumber", json!([number, false])),
            Resolution::Answer(Ok(Value::Null)),
            "{number}"
        );
        assert!(
            matches!(
                decide("eth_getBalance", json!([who, number])),
                Resolution::Answer(Err(_))
            ),
            "{number}"
        );
        assert_eq!(
            decide(
                "eth_getLogs",
                json!([{"fromBlock": "0x9", "toBlock": number}])
            ),
            Resolution::Rewrite(json!([{"fromBlock": "0x9", "toBlock": "0xa"}])),
            "{number}"
        );
        assert_eq!(
            decide("eth_getLogs", json!([{"fromBlock": number}])),
            Resolution::Answer(Ok(json!([]))),
            "{number}"
        );
    }
    // `safe` and `finalized` in any case are capped.
    let tags = Tags {
        latest: 10,
        safe: Some(9),
        finalized: Some(9),
    };
    let at = |method: &str, params: Value| {
        let raw = serde_json::value::to_raw_value(&params).unwrap();
        assert!(names_a_held_tag(Some(&raw)), "{params}");
        resolve_at(method, Some(&raw), &tags)
    };
    for tag in ["Safe", "SAFE", "Finalized", "FINALIZED"] {
        assert_eq!(
            at("eth_getBlockByNumber", json!([tag, false])),
            Resolution::Rewrite(json!(["0x9", false])),
            "{tag}"
        );
        assert_eq!(
            at("eth_getBalance", json!([who, {"blockNumber": tag}])),
            Resolution::Rewrite(json!([who, {"blockNumber": "0x9"}])),
            "{tag}"
        );
        assert_eq!(
            at("eth_getLogs", json!([{"fromBlock": tag, "toBlock": tag}])),
            Resolution::Rewrite(json!([{"fromBlock": "0x9", "toBlock": "0x9"}])),
            "{tag}"
        );
    }
    // `pending` in any case keeps reth's meaning.
    for tag in ["pending", "Pending", "PENDING"] {
        assert_eq!(
            decide("eth_getLogs", json!([{"fromBlock": tag}])),
            Resolution::Pass,
            "{tag}"
        );
    }
    // trace_filter reads its range with ruint: each spelling is a number.
    for to in [
        json!("0XB"),
        json!("0o13"),
        json!("0b1011"),
        json!("11_"),
        json!(11),
    ] {
        assert_eq!(
            decide("trace_filter", json!([{"fromBlock": "0x9", "toBlock": to}])),
            Resolution::Rewrite(json!([{"fromBlock": "0x9", "toBlock": "0xa"}])),
            "{to}"
        );
        assert_eq!(
            decide("trace_filter", json!([{"fromBlock": to}])),
            Resolution::Answer(Ok(json!([]))),
            "{to}"
        );
    }
    assert!(matches!(
        decide("trace_filter", json!([{"fromBlock": "latest"}])),
        Resolution::Answer(Err(_))
    ));

    // Through the stack: the mock answers at the block it is asked for and
    // panics on a tag it does not know, so a forwarded `Latest` would show.
    let d1 = D1::new();
    let (url, _server) = d1.server().await;
    for tag in ["Latest", "LATEST"] {
        assert_eq!(
            result(&url, "eth_getBlockByNumber", json!([tag, false])).await["number"],
            json!("0xa"),
            "{tag}"
        );
        assert_eq!(
            result(&url, "eth_getBalance", json!([who, tag])).await,
            json!("0xa"),
            "{tag}"
        );
        assert_eq!(
            result(
                &url,
                "eth_getLogs",
                json!([{"fromBlock": tag, "toBlock": tag}])
            )
            .await,
            json!([{"blockNumber": "0xa", "blockHash": h(10)}]),
            "{tag}"
        );
    }
    assert_eq!(
        result(&url, "eth_getBlockByNumber", json!(["0XB", false])).await,
        Value::Null
    );
    assert_eq!(
        result(
            &url,
            "eth_getLogs",
            json!([{"fromBlock": "0XA", "toBlock": "0XB"}])
        )
        .await,
        json!([{"blockNumber": "0xa", "blockHash": h(10)}])
    );
}

/// Review R1 (third review): the key `blockHash` alone does not make a
/// filter name one block. A null hash is no hash, and `trace_filter`
/// ignores the hash whatever it is: both are ended at the committed head.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_null_or_ignored_block_hash_does_not_hide_a_range() {
    assert_eq!(
        decide("eth_getLogs", json!([{"blockHash": null}])),
        Resolution::Rewrite(json!([{"fromBlock": "0xa", "toBlock": "0xa"}]))
    );
    assert_eq!(
        decide(
            "eth_getLogs",
            json!([{"blockHash": null, "fromBlock": "latest"}])
        ),
        Resolution::Rewrite(json!([{"fromBlock": "0xa", "toBlock": "0xa"}]))
    );
    assert_eq!(
        decide(
            "eth_getLogs",
            json!([{"blockHash": null, "toBlock": "0xb"}])
        ),
        Resolution::Rewrite(json!([{"fromBlock": "0xa", "toBlock": "0xa"}]))
    );
    // A real hash still names one block and is left alone.
    assert_eq!(
        decide("eth_getLogs", json!([{"blockHash": h(11)}])),
        Resolution::Pass
    );
    assert_eq!(
        decide("trace_filter", json!([{"blockHash": null}])),
        Resolution::Rewrite(json!([{"fromBlock": "0xa", "toBlock": "0xa"}]))
    );
    assert_eq!(
        decide("trace_filter", json!([{"blockHash": h(11)}])),
        Resolution::Rewrite(json!([{"fromBlock": "0xa", "toBlock": "0xa"}]))
    );
    assert_eq!(
        decide(
            "trace_filter",
            json!([{"blockHash": h(3), "toBlock": "0xb"}])
        ),
        Resolution::Rewrite(json!([{"fromBlock": "0xa", "toBlock": "0xa"}]))
    );
    assert_eq!(
        decide(
            "trace_filter",
            json!([{"blockHash": h(3), "fromBlock": "0xb"}])
        ),
        Resolution::Answer(Ok(json!([])))
    );
    // The resolver's own answer to parameters that do not parse (it is
    // also what refuses them while `latest` is unknown).
    let raw = RawValue::from_string(r#"[{"blockHash":null}, 1e999]"#.to_owned()).unwrap();
    assert!(matches!(
        resolve("eth_getLogs", Some(&raw), 10),
        Resolution::Answer(Err(_))
    ));

    // A validator: N = 10, reth's head B = 11. Block 11 is never read.
    let d1 = D1::new();
    let (url, _server) = d1.server().await;
    let at_n = json!([{"blockNumber": "0xa", "blockHash": h(10)}]);
    for filter in [
        json!({"blockHash": null}),
        json!({"blockHash": null, "fromBlock": "latest"}),
        json!({"blockHash": null, "toBlock": "0xb"}),
    ] {
        assert_eq!(
            result(&url, "eth_getLogs", json!([filter])).await,
            at_n,
            "{filter}"
        );
    }
    // A filter installed with a null hash is kept by this layer and polled
    // from the committed head, once.
    let filter = result(&url, "eth_newFilter", json!([{"blockHash": null}])).await;
    assert_eq!(
        result(&url, "eth_getFilterLogs", json!([filter])).await,
        at_n
    );
    assert_eq!(
        result(&url, "eth_getFilterChanges", json!([filter])).await,
        at_n
    );
    assert_eq!(
        result(&url, "eth_getFilterChanges", json!([filter])).await,
        json!([])
    );
    d1.commit(11);
    assert_eq!(
        result(&url, "eth_getFilterChanges", json!([filter])).await,
        json!([{"blockNumber": "0xb", "blockHash": h(11)}])
    );
}

/// #155 fourth review, T1: an installed filter with a null `blockHash` is
/// polled from its cursor, not at the head alone. Two blocks commit between
/// two polls; both are answered. (A poll that took the `blockHash` key for a
/// named block would leave `fromBlock` unset and read the head block only.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_null_block_hash_filter_polls_every_block_committed_since_the_last_poll() {
    let d1 = D1::new();
    let (url, _server) = d1.server().await;
    let block = |number: u64| json!({"blockNumber": quantity(number), "blockHash": h(number)});
    let filter = result(&url, "eth_newFilter", json!([{"blockHash": null}])).await;
    assert_eq!(
        result(&url, "eth_getFilterChanges", json!([filter])).await,
        json!([block(10)])
    );
    // Reth's head runs ahead (B = 13); blocks 11 and 12 commit.
    d1.el_head(13);
    d1.commit(11);
    d1.commit(12);
    assert_eq!(
        result(&url, "eth_getFilterChanges", json!([filter])).await,
        json!([block(11), block(12)]),
        "both blocks committed since the last poll"
    );
    assert_eq!(
        result(&url, "eth_getFilterChanges", json!([filter])).await,
        json!([])
    );
    // Three more, with block 16 still above the committed head at the end.
    d1.el_head(16);
    for number in 13..=15 {
        d1.commit(number);
    }
    assert_eq!(
        result(&url, "eth_getFilterChanges", json!([filter])).await,
        json!([block(13), block(14), block(15)])
    );
}

/// Reviews N1 and N3: the layer's own refusals, with no CP1 gate under it:
/// on a genesis-synced validator and in the start-up window.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn named_and_unreadable_parameters_are_refused_by_this_layer_alone() {
    let who = "0x0000000000000000000000000000000000000001";
    for (what, d1) in [
        ("committed head", D1::new()),
        ("start-up window", undecided()),
    ] {
        let (url, _server) = d1.server().await;
        for (method, params) in [
            ("eth_blockNumber", json!({"x": 1})),
            (
                "eth_getBalance",
                json!({"address": who, "block_number": "latest"}),
            ),
            (
                "eth_getBlockByNumber",
                json!({"number": "latest", "full": false}),
            ),
            ("eth_call", json!({"request": {}, "block_number": "latest"})),
            ("eth_getLogs", json!({"filter": {}})),
            ("eth_newFilter", json!({"filter": {}})),
            ("eth_newBlockFilter", json!({"x": 1})),
            ("eth_getFilterChanges", json!({"id": "0x1"})),
            (
                "eth_simulateV1",
                json!({"payload": {}, "block_number": "latest"}),
            ),
            (
                "trace_call",
                json!({"call": {}, "trace_types": [], "block_id": "latest"}),
            ),
        ] {
            let answer = post(&url, call(1, method, params)).await;
            assert_eq!(
                answer["error"]["code"],
                json!(INVALID_PARAMS_CODE),
                "{what} {method}: {answer}"
            );
            let message = answer["error"]["message"].as_str().unwrap();
            assert!(
                message.contains("named") && !message.contains("snapshot"),
                "{what} {method}: {message}"
            );
        }
        // No gate under this layer: only the requests it reads are its
        // to refuse (`eth_getBlockByHash` is not one of them).
        for (method, params) in unreadable_requests() {
            if method == "eth_getBlockByHash" {
                continue;
            }
            let request = call_text(method, &params);
            let answer = post_text(&url, &request).await;
            assert_eq!(
                answer["error"]["code"],
                json!(INVALID_PARAMS_CODE),
                "{what} {method} {params}: {answer}"
            );
            let answer = post_text(&url, &format!("[{request}]")).await;
            assert_eq!(
                answer[0]["error"]["code"],
                json!(INVALID_PARAMS_CODE),
                "{what} batch {method} {params}: {answer}"
            );
        }
        // Positional requests and no parameters at all are untouched.
        let answer = post(&url, call(1, "eth_chainId", json!({"x": 1}))).await;
        assert_ne!(
            answer["error"]["code"],
            json!(INVALID_PARAMS_CODE),
            "{what}"
        );
    }
}

/// A CP1 node without a committed head (an observer): filter requests reach
/// the CP1 gate itself, which refuses a range below the first body when the
/// filter is installed (review L4).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cp1_observer_refuses_a_filter_below_the_snapshot_at_install() {
    use crate::cp1_rpc::{BELOW_SNAPSHOT_CODE, Cp1SnapshotLayer, SnapshotBounds, SnapshotHashes};
    use jsonrpsee::types::error::METHOD_NOT_FOUND_CODE;
    const P: u64 = 10;
    let chain = Arc::new(MockChain::default());
    chain.best.store(P + 2, Ordering::SeqCst);
    let tip = CommittedTip::default();
    let bounds = SnapshotBounds::at(P, h(P + 1));
    let hashes = SnapshotHashes::default();
    assert!(hashes.fill((bounds.headers_from..=P).map(|number| (h(number), number))));
    let server = Server::builder()
        .set_rpc_middleware(
            RpcServiceBuilder::new()
                .layer(CommittedPinLayer::new(tip.clone()))
                .layer(ConcurrentBatchLayer::default())
                .layer(CommittedLatestLayer::new(tip))
                .layer(Cp1SnapshotLayer::new(bounds).with_hashes(hashes)),
        )
        .build("127.0.0.1:0")
        .await
        .unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let _server = server.start(mock_reth(chain));

    let padded = format!("0x{:064x}", 5);
    for filter in [
        json!({"fromBlock": "0x5"}),
        json!({"fromBlock": "0X5"}),
        json!({"fromBlock": padded}),
        json!({"toBlock": "0x5"}),
        json!({"blockHash": h(P)}),
    ] {
        for method in ["eth_newFilter", "trace_filter"] {
            if method == "trace_filter" && filter.get("fromBlock") == Some(&json!(padded)) {
                continue;
            }
            let answer = post(&url, call(1, method, json!([filter]))).await;
            assert_eq!(
                answer["error"]["code"],
                json!(BELOW_SNAPSHOT_CODE),
                "{method} {filter}: {answer}"
            );
        }
    }
    // Parameters that do not parse as a whole (review N1).
    assert_unreadable_requests_are_refused(&url).await;
    // Named parameters: refused by the gate.
    for method in ["eth_newFilter", "trace_filter", "eth_getLogs"] {
        let answer = post(
            &url,
            call(1, method, json!({"filter": {"fromBlock": "0x5"}})),
        )
        .await;
        assert_eq!(
            answer["error"]["code"],
            json!(INVALID_PARAMS_CODE),
            "{method}: {answer}"
        );
    }
    // A range the node holds is forwarded: the mock has neither method.
    for method in ["eth_newFilter", "trace_filter"] {
        let answer = post(&url, call(1, method, json!([{"fromBlock": "0xb"}]))).await;
        assert_eq!(
            answer["error"]["code"],
            json!(METHOD_NOT_FOUND_CODE),
            "{method}: {answer}"
        );
    }
}

#[test]
fn safe_and_finalized_are_answered_at_most_one_below_latest() {
    let tags = Tags {
        latest: 10,
        safe: Some(9),
        finalized: Some(9),
    };
    let at = |method: &str, params: Value| {
        let raw = serde_json::value::to_raw_value(&params).unwrap();
        resolve_at(method, Some(&raw), &tags)
    };
    assert_eq!(
        at("eth_getBlockByNumber", json!(["safe", false])),
        Resolution::Rewrite(json!(["0x9", false]))
    );
    let who = "0x0000000000000000000000000000000000000001";
    assert_eq!(
        at("eth_getBalance", json!([who, {"blockNumber": "finalized"}])),
        Resolution::Rewrite(json!([who, {"blockNumber": "0x9"}]))
    );
    assert_eq!(
        at("eth_callMany", json!([[], {"blockNumber": "safe"}])),
        Resolution::Rewrite(json!([[], {"blockNumber": "0x9"}]))
    );
    assert_eq!(
        at("eth_getLogs", json!([{"fromBlock": "finalized", "toBlock": "safe"}])),
        Resolution::Rewrite(json!([{"fromBlock": "0x9", "toBlock": "0x9"}]))
    );
    // `pending` and an unknown tag stay reth's.
    assert_eq!(at("eth_getBlockByNumber", json!(["pending", false])), Resolution::Pass);
    let unknown = Tags::at(10);
    let raw = serde_json::value::to_raw_value(&json!(["safe", false])).unwrap();
    assert_eq!(
        resolve_at("eth_getBlockByNumber", Some(&raw), &unknown),
        Resolution::Pass
    );
}

/// The clamp on its own: reth applies the forkchoice update that makes
/// N + 1 its head and moves safe and finalized to N before the committed
/// head N + 1 reaches the resolver (mxv1 m3, 05:47:01.038Z: 44/44/44).
/// `safe` and `finalized` still answer N - 1.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_out_of_order_forkchoice_never_lifts_safe_to_latest() {
    let d1 = D1::new();
    *d1.chain.tags.lock().unwrap() = Some((10, 10));
    let (url, _server) = d1.server().await;
    let number = |block: Value| block["number"].clone();
    assert_eq!(result(&url, "eth_blockNumber", json!([])).await, json!("0xa"));
    assert_eq!(
        number(result(&url, "eth_getBlockByNumber", json!(["safe", false])).await),
        json!("0x9")
    );
    assert_eq!(
        number(result(&url, "eth_getHeaderByNumber", json!(["finalized"])).await),
        json!("0x9")
    );
    let who = "0x0000000000000000000000000000000000000001";
    assert_eq!(
        result(&url, "eth_getBalance", json!([who, "safe"])).await,
        json!("0x9")
    );
    // A batch reads one latest and tags below it.
    let batch = post(
        &url,
        json!([
            call(1, "eth_getBlockByNumber", json!(["latest", false])),
            call(2, "eth_getBlockByNumber", json!(["safe", false])),
            call(3, "eth_getBlockByNumber", json!(["finalized", false])),
        ]),
    )
    .await;
    let mut numbers: Vec<(u64, Value)> = batch
        .as_array()
        .unwrap()
        .iter()
        .map(|answer| (answer["id"].as_u64().unwrap(), answer["result"]["number"].clone()))
        .collect();
    numbers.sort_by_key(|(id, _)| *id);
    assert_eq!(
        numbers,
        vec![(1, json!("0xa")), (2, json!("0x9")), (3, json!("0x9"))]
    );

    // N + 1 reaches the resolver: reth's tags (N) are below it and pass.
    d1.commit(11);
    assert_eq!(
        number(result(&url, "eth_getBlockByNumber", json!(["safe", false])).await),
        json!("0xa")
    );
}

/// At genesis latest, safe and finalized are all block 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn at_genesis_every_tag_is_block_zero() {
    let chain = Arc::new(MockChain::default());
    *chain.tags.lock().unwrap() = Some((0, 0));
    let head = CommittedHeadHandle::default();
    let tip = CommittedTip::new(Some(head.clone()));
    tip.set_chain(chain.clone());
    let d1 = D1 { chain, head, tip };
    d1.commit(0);
    let (url, _server) = d1.server().await;
    for tag in ["latest", "safe", "finalized"] {
        assert_eq!(
            result(&url, "eth_getBlockByNumber", json!([tag, false])).await["number"],
            json!("0x0"),
            "{tag}"
        );
    }
}

/// The resolver moves `latest` to a published head only once reth holds it
/// as canonical: the head is published ahead of its forkchoice update.
#[test]
fn a_head_published_ahead_of_its_forkchoice_waits_for_reth() {
    let d1 = D1::new();
    d1.el_head(10);
    d1.commit(10);
    assert_eq!(d1.tip.latest(), Some(10));
    // Published, not yet canonical on reth.
    d1.commit(11);
    assert_eq!(d1.tip.latest(), Some(10));
    d1.el_head(11);
    assert_eq!(d1.tip.latest(), Some(11));
}
