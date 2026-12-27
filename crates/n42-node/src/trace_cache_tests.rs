use super::*;
use alloy_primitives::{Address, U256};
use alloy_rpc_types_trace::geth::{
    CallConfig, CallFrame, GethDebugTracerConfig, GethDefaultTracingOptions, GethTrace,
};
use std::sync::atomic::AtomicUsize;

/// Blocks `b` (hash `b + 1`) of `txs[b]` transactions; tx hash `(b, i)`
/// encodes its place. Its call frame's value is `b * 1000 + i`. Block numbers
/// map to block indices through `canonical` (a reorg swaps an entry).
struct Fake {
    txs: Vec<usize>,
    canonical: Mutex<Vec<usize>>,
    block_calls: AtomicUsize,
    block_by_number_calls: AtomicUsize,
    tx_calls: AtomicUsize,
    fail_block: Option<usize>,
}

fn tx_hash(b: usize, i: usize) -> B256 {
    let mut h = [0u8; 32];
    h[0] = 1;
    h[8..16].copy_from_slice(&(b as u64).to_be_bytes());
    h[16..24].copy_from_slice(&(i as u64).to_be_bytes());
    B256::from(h)
}

fn block_hash(b: usize) -> B256 {
    B256::from(U256::from(b + 1))
}

fn frame(b: usize, i: usize) -> DebugTrace {
    DebugTrace::Geth(GethTrace::CallTracer(CallFrame {
        from: Address::ZERO,
        // Wrapping: the fallback decodes an unknown hash into huge b and i.
        value: Some(U256::from(b.wrapping_mul(1000).wrapping_add(i))),
        typ: "CALL".into(),
        ..Default::default()
    }))
}

fn frame_json(b: usize, i: usize) -> String {
    serde_json::to_string(&frame(b, i)).unwrap()
}

fn block_result(b: usize, n: usize) -> Vec<BlockTrace> {
    (0..n)
        .map(|i| TraceResult::Success {
            result: frame(b, i),
            tx_hash: Some(tx_hash(b, i)),
        })
        .collect()
}

fn decode(hash: B256) -> (usize, usize) {
    let b = u64::from_be_bytes(hash[8..16].try_into().unwrap()) as usize;
    let i = u64::from_be_bytes(hash[16..24].try_into().unwrap()) as usize;
    (b, i)
}

fn cache(fake: Arc<Fake>, config: TraceCacheConfig) -> Arc<BlockTraceCache> {
    let f = fake.clone();
    let locate_tx: LocateTxFn = Arc::new(move |hash: B256| {
        let f = f.clone();
        Box::pin(async move {
            if hash[0] != 1 {
                return None;
            }
            let (b, i) = decode(hash);
            Some(TxLocation {
                block_hash: block_hash(b),
                index: i,
                block_txs: f.txs[b],
            })
        })
    });
    let f = fake.clone();
    let locate_block: LocateBlockFn = Arc::new(move |block: BlockRef| {
        let f = f.clone();
        Box::pin(async move {
            let b = match block {
                BlockRef::Hash(hash) => U256::from_be_bytes(hash.0).to::<usize>().checked_sub(1)?,
                BlockRef::Number(n) => *f.canonical.lock().unwrap().get(n as usize)?,
            };
            Some((block_hash(b), *f.txs.get(b)?))
        })
    });
    let f = fake.clone();
    let trace_block: TraceBlockFn = Arc::new(move |hash: B256, opts| {
        let f = f.clone();
        Box::pin(async move {
            assert!(
                opts.is_none_or(|o| o.timeout.is_none()),
                "the block trace runs without the request's timeout"
            );
            f.block_calls.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            let b = U256::from_be_bytes(hash.0).to::<usize>() - 1;
            if f.fail_block == Some(b) {
                return Err(ErrorObjectOwned::owned(-32000, "boom", None::<()>));
            }
            Ok(block_result(b, f.txs[b]))
        })
    });
    let f = fake.clone();
    let trace_block_by_number: TraceBlockByNumberFn = Arc::new(move |block, _| {
        let f = f.clone();
        Box::pin(async move {
            f.block_by_number_calls.fetch_add(1, Ordering::SeqCst);
            let n = block.as_number().unwrap_or(0) as usize;
            let b = f.canonical.lock().unwrap()[n];
            Ok(block_result(b, f.txs[b]))
        })
    });
    let f = fake;
    let trace_tx: TraceTxFn = Arc::new(move |hash: B256, _| {
        let f = f.clone();
        Box::pin(async move {
            f.tx_calls.fetch_add(1, Ordering::SeqCst);
            let (b, i) = decode(hash);
            Ok(frame(b, i))
        })
    });
    Arc::new(BlockTraceCache::new(
        config,
        TraceBackend {
            locate_tx,
            locate_block,
            trace_block,
            trace_block_by_number,
            trace_tx,
        },
    ))
}

fn call_tracer() -> Option<GethDebugTracingOptions> {
    Some(GethDebugTracingOptions::call_tracer(Default::default()))
}

fn fake_with(txs: Vec<usize>, fail_block: Option<usize>) -> Arc<Fake> {
    let canonical = (0..txs.len()).collect();
    Arc::new(Fake {
        txs,
        canonical: Mutex::new(canonical),
        block_calls: AtomicUsize::new(0),
        block_by_number_calls: AtomicUsize::new(0),
        tx_calls: AtomicUsize::new(0),
        fail_block,
    })
}

fn fake(txs: Vec<usize>) -> Arc<Fake> {
    fake_with(txs, None)
}

/// The bytes a block of `n` call frames is charged.
fn block_bytes(b: usize, n: usize) -> usize {
    BlockTraces::from_results(&block_result(b, n))
        .unwrap()
        .bytes()
}

#[tokio::test]
async fn every_transaction_of_a_block_from_one_trace() {
    let f = fake(vec![10, 10]);
    let c = cache(f.clone(), TraceCacheConfig::default());
    for i in 0..10 {
        let got = c
            .trace_transaction(tx_hash(1, i), call_tracer())
            .await
            .unwrap();
        assert_eq!(got.get(), frame_json(1, i));
    }
    assert_eq!(f.block_calls.load(Ordering::SeqCst), 1);
    assert_eq!(f.tx_calls.load(Ordering::SeqCst), 0);
    assert_eq!(c.stats.hits.load(Ordering::Relaxed), 10);
    assert_eq!(
        c.stats.bytes.load(Ordering::Relaxed) as usize,
        block_bytes(1, 10)
    );
}

#[tokio::test]
async fn concurrent_requests_share_one_block_trace() {
    let f = fake(vec![50]);
    let c = cache(f.clone(), TraceCacheConfig::default());
    let all = futures::future::join_all((0..50).map(|i| {
        let c = c.clone();
        async move {
            c.trace_transaction(tx_hash(0, i), call_tracer())
                .await
                .unwrap()
                .get()
                .to_owned()
        }
    }))
    .await;
    assert_eq!(all, (0..50).map(|i| frame_json(0, i)).collect::<Vec<_>>());
    assert_eq!(f.block_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn the_key_is_every_option_but_the_timeout() {
    let base = GethDebugTracingOptions::call_tracer(Default::default());
    let key = cache_key(&base).unwrap();
    let mut with_timeout = base.clone();
    with_timeout.timeout = Some("5s".into());
    assert_eq!(
        cache_key(&with_timeout).unwrap(),
        key,
        "timeout is not part of it"
    );
    // The tracer, its config and the default-tracer flags each change it.
    let variants = [
        GethDebugTracingOptions::call_tracer(CallConfig {
            only_top_call: Some(true),
            ..Default::default()
        }),
        GethDebugTracingOptions::call_tracer(CallConfig {
            with_log: Some(true),
            ..Default::default()
        }),
        GethDebugTracingOptions {
            config: GethDefaultTracingOptions {
                disable_storage: Some(true),
                ..Default::default()
            },
            ..base.clone()
        },
        GethDebugTracingOptions {
            config: GethDefaultTracingOptions {
                limit: Some(1),
                ..Default::default()
            },
            ..base.clone()
        },
        GethDebugTracingOptions::new_tracer(GethDebugBuiltInTracerType::FlatCallTracer),
        GethDebugTracingOptions::new_tracer(GethDebugBuiltInTracerType::PreStateTracer),
        GethDebugTracingOptions::prestate_tracer(alloy_rpc_types_trace::geth::PreStateConfig {
            diff_mode: Some(true),
            ..Default::default()
        }),
    ];
    let mut keys = vec![key];
    for v in &variants {
        let k = cache_key(v).unwrap();
        assert!(!keys.contains(&k), "{k} collides");
        keys.push(k);
    }
    // Uncacheable tracers have no key.
    assert!(cache_key(&GethDebugTracingOptions::default()).is_none());
    assert!(
        cache_key(&GethDebugTracingOptions::new_tracer(
            GethDebugBuiltInTracerType::FourByteTracer
        ))
        .is_none()
    );
}

#[tokio::test]
async fn timeout_does_not_split_the_key_but_a_config_does() {
    let f = fake(vec![8]);
    let c = cache(f.clone(), TraceCacheConfig::default());
    let mut with_timeout = call_tracer();
    with_timeout.as_mut().unwrap().timeout = Some("5s".into());
    c.trace_transaction(tx_hash(0, 0), with_timeout)
        .await
        .unwrap();
    c.trace_transaction(tx_hash(0, 1), call_tracer())
        .await
        .unwrap();
    assert_eq!(f.block_calls.load(Ordering::SeqCst), 1);
    let only_top = GethDebugTracingOptions::call_tracer(CallConfig {
        only_top_call: Some(true),
        ..Default::default()
    });
    c.trace_transaction(tx_hash(0, 2), Some(only_top))
        .await
        .unwrap();
    assert_eq!(f.block_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_reorged_number_is_traced_again_under_its_new_hash() {
    // Blocks 0 and 1 are both candidates for height 0.
    let f = fake(vec![6, 6]);
    let c = cache(f.clone(), TraceCacheConfig::default());
    let first = c
        .trace_block_by_number(BlockNumberOrTag::Number(0), call_tracer())
        .await
        .unwrap();
    assert_eq!(
        first.get(),
        serde_json::to_string(&block_result(0, 6)).unwrap()
    );
    f.canonical.lock().unwrap()[0] = 1;
    let after = c
        .trace_block_by_number(BlockNumberOrTag::Number(0), call_tracer())
        .await
        .unwrap();
    assert_eq!(
        after.get(),
        serde_json::to_string(&block_result(1, 6)).unwrap(),
        "the new canonical block, not the cached old one"
    );
    assert_eq!(f.block_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn other_tracers_small_blocks_and_unknown_txs_fall_back() {
    let f = fake(vec![2, 10]);
    let c = cache(f.clone(), TraceCacheConfig::default());
    // A block under min_block_txs.
    c.trace_transaction(tx_hash(0, 1), call_tracer())
        .await
        .unwrap();
    // No options (the struct logger), the struct logger by default options, a JS tracer.
    c.trace_transaction(tx_hash(1, 1), None).await.unwrap();
    c.trace_transaction(tx_hash(1, 1), Some(GethDebugTracingOptions::default()))
        .await
        .unwrap();
    let js = GethDebugTracingOptions {
        tracer: Some(GethDebugTracerType::JsTracer("{}".into())),
        tracer_config: GethDebugTracerConfig::default(),
        ..Default::default()
    };
    c.trace_transaction(tx_hash(1, 1), Some(js)).await.unwrap();
    // An unknown transaction.
    let unknown = c
        .trace_transaction(B256::repeat_byte(9), call_tracer())
        .await
        .unwrap();
    let (b, i) = decode(B256::repeat_byte(9));
    assert_eq!(unknown.get(), frame_json(b, i), "reth's answer, serialized");
    assert_eq!(f.block_calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.tx_calls.load(Ordering::SeqCst), 5);
}

#[tokio::test]
async fn a_failed_block_trace_falls_back_once_per_block() {
    let f = fake_with(vec![6], Some(0));
    let c = cache(f.clone(), TraceCacheConfig::default());
    for i in 0..6 {
        let got = c
            .trace_transaction(tx_hash(0, i), call_tracer())
            .await
            .unwrap();
        assert_eq!(got.get(), frame_json(0, i));
    }
    assert_eq!(
        f.block_calls.load(Ordering::SeqCst),
        1,
        "the failure is remembered"
    );
    assert_eq!(f.tx_calls.load(Ordering::SeqCst), 6);
    // The whole-block request gets reth's own error.
    let err = c
        .trace_block_by_hash(block_hash(0), call_tracer())
        .await
        .unwrap_err();
    assert_eq!(err.message(), "boom");
}

#[tokio::test]
async fn least_recently_used_blocks_are_evicted_by_bytes() {
    let f = fake(vec![10, 10, 10]);
    let one = block_bytes(0, 10);
    let config = TraceCacheConfig {
        max_bytes: 2 * one + one / 2,
        min_block_txs: 4,
    };
    let c = cache(f.clone(), config);
    c.trace_transaction(tx_hash(0, 0), call_tracer())
        .await
        .unwrap();
    c.trace_transaction(tx_hash(1, 0), call_tracer())
        .await
        .unwrap();
    c.trace_transaction(tx_hash(0, 1), call_tracer())
        .await
        .unwrap(); // 0 is now the most recent
    c.trace_transaction(tx_hash(2, 0), call_tracer())
        .await
        .unwrap(); // evicts 1
    assert_eq!(f.block_calls.load(Ordering::SeqCst), 3);
    assert!(c.stats.bytes.load(Ordering::Relaxed) as usize <= config.max_bytes);
    c.trace_transaction(tx_hash(0, 2), call_tracer())
        .await
        .unwrap();
    assert_eq!(f.block_calls.load(Ordering::SeqCst), 3, "block 0 stayed");
    c.trace_transaction(tx_hash(1, 2), call_tracer())
        .await
        .unwrap();
    assert_eq!(
        f.block_calls.load(Ordering::SeqCst),
        4,
        "block 1 was evicted"
    );
}

#[tokio::test]
async fn a_block_over_the_bound_is_answered_once_then_per_transaction() {
    let f = fake(vec![30]);
    let c = cache(
        f.clone(),
        TraceCacheConfig {
            max_bytes: block_bytes(0, 30) - 1,
            min_block_txs: 4,
        },
    );
    let got = c
        .trace_transaction(tx_hash(0, 3), call_tracer())
        .await
        .unwrap();
    assert_eq!(got.get(), frame_json(0, 3), "the first request is answered");
    assert_eq!(c.stats.oversized.load(Ordering::Relaxed), 1);
    assert_eq!(c.stats.bytes.load(Ordering::Relaxed), 0, "nothing is held");
    let got = c
        .trace_transaction(tx_hash(0, 4), call_tracer())
        .await
        .unwrap();
    assert_eq!(got.get(), frame_json(0, 4));
    assert_eq!(f.block_calls.load(Ordering::SeqCst), 1, "not traced again");
    assert_eq!(
        f.tx_calls.load(Ordering::SeqCst),
        1,
        "reth's per-transaction path"
    );
}

#[tokio::test]
async fn zero_bytes_turns_it_off() {
    let f = fake(vec![10]);
    let c = cache(
        f.clone(),
        TraceCacheConfig {
            max_bytes: 0,
            min_block_txs: 4,
        },
    );
    c.trace_transaction(tx_hash(0, 1), call_tracer())
        .await
        .unwrap();
    assert_eq!(f.block_calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.tx_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn cached_answers_are_the_bytes_reth_serializes() {
    let results: Vec<BlockTrace> = vec![
        TraceResult::Success {
            result: frame(3, 0),
            tx_hash: Some(tx_hash(3, 0)),
        },
        TraceResult::Error {
            error: "execution reverted".into(),
            tx_hash: Some(tx_hash(3, 1)),
        },
        TraceResult::Success {
            result: frame(3, 2),
            tx_hash: None,
        },
    ];
    let traces = BlockTraces::from_results(&results).unwrap();
    assert_eq!(
        traces.block_json().unwrap().get(),
        serde_json::to_string(&results).unwrap()
    );
    let CachedItem::Success { result, .. } = &traces.items[0] else {
        panic!("a success")
    };
    assert_eq!(result.get(), frame_json(3, 0));
}

#[tokio::test]
async fn block_requests_share_the_entries() {
    let f = fake(vec![10, 2]);
    let c = cache(f.clone(), TraceCacheConfig::default());
    // By number fills the entry; by hash and per transaction reuse it.
    let by_number = c
        .trace_block_by_number(BlockNumberOrTag::Number(0), call_tracer())
        .await
        .unwrap();
    assert_eq!(
        by_number.get(),
        serde_json::to_string(&block_result(0, 10)).unwrap()
    );
    let by_hash = c
        .trace_block_by_hash(block_hash(0), call_tracer())
        .await
        .unwrap();
    assert_eq!(by_hash.get(), by_number.get());
    c.trace_transaction(tx_hash(0, 7), call_tracer())
        .await
        .unwrap();
    assert_eq!(f.block_calls.load(Ordering::SeqCst), 1);
    assert_eq!(f.block_by_number_calls.load(Ordering::SeqCst), 0);
    // Tags, small blocks and the struct logger go to reth's handlers.
    c.trace_block_by_number(BlockNumberOrTag::Latest, call_tracer())
        .await
        .unwrap();
    c.trace_block_by_number(BlockNumberOrTag::Number(1), call_tracer())
        .await
        .unwrap();
    c.trace_block_by_number(BlockNumberOrTag::Number(0), None)
        .await
        .unwrap();
    assert_eq!(f.block_by_number_calls.load(Ordering::SeqCst), 3);
    c.trace_block_by_hash(block_hash(0), None).await.unwrap();
    assert_eq!(f.block_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn the_rpc_methods_take_optional_options() {
    let f = fake(vec![10]);
    let module = cache(f.clone(), TraceCacheConfig::default()).into_rpc();
    let request = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"debug_traceTransaction","params":["{}",{{"tracer":"callTracer","timeout":"5s"}}]}}"#,
        tx_hash(0, 3)
    );
    let (response, _) = module.raw_json_request(&request, 1).await.unwrap();
    assert_eq!(
        response.as_str(),
        format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{}}}"#,
            frame_json(0, 3)
        )
    );
    assert_eq!(f.block_calls.load(Ordering::SeqCst), 1);
    let request = format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"debug_traceTransaction","params":["{}"]}}"#,
        tx_hash(0, 4)
    );
    let (response, _) = module.raw_json_request(&request, 1).await.unwrap();
    let value: serde_json::Value = serde_json::from_str(response.as_str()).unwrap();
    assert!(value.get("result").is_some(), "{value}");
    assert_eq!(
        f.tx_calls.load(Ordering::SeqCst),
        1,
        "no tracer: the struct logger, per transaction"
    );
    let request = r#"{"jsonrpc":"2.0","id":3,"method":"debug_traceBlockByNumber","params":["0x0",{"tracer":"callTracer"}]}"#;
    let (response, _) = module.raw_json_request(request, 1).await.unwrap();
    assert_eq!(
        response.as_str(),
        format!(
            r#"{{"jsonrpc":"2.0","id":3,"result":{}}}"#,
            serde_json::to_string(&block_result(0, 10)).unwrap()
        )
    );
    assert_eq!(
        f.block_calls.load(Ordering::SeqCst),
        1,
        "from the cached entry"
    );
}
