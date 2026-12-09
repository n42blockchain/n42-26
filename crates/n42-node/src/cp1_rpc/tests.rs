use super::*;
use jsonrpsee::{
    RpcModule,
    core::middleware::RpcServiceBuilder,
    server::{Server, ServerHandle},
};

/// H = 1000: headers from 745, state from 1000, blocks from 1001.
fn bounds() -> SnapshotBounds {
    SnapshotBounds::at(1000, B256::repeat_byte(0xab))
}

fn decide(method: &str, params: Value) -> Gate {
    let raw = serde_json::value::to_raw_value(&params).unwrap();
    gate(method, Some(&raw), &bounds(), &hashes())
}

/// The hash the init indexed for block `number` (745..=1000).
fn hash(number: u64) -> B256 {
    B256::left_padding_from(&number.to_be_bytes())
}

fn hashes() -> SnapshotHashes {
    let hashes = SnapshotHashes::default();
    assert!(hashes.fill((745..=1000).map(|number| (hash(number), number))));
    hashes
}

#[test]
fn hashes_below_the_first_body_are_gated_by_their_numbers() {
    let who = "0x0000000000000000000000000000000000000001";
    // H's body and the ancestors' are init placeholders: never a block.
    for method in [
        "eth_getBlockByHash",
        "eth_getBlockTransactionCountByHash",
        "eth_getUncleCountByBlockHash",
        "eth_getUncleByBlockHashAndIndex",
        "eth_getTransactionByBlockHashAndIndex",
        "eth_getRawTransactionByBlockHashAndIndex",
        "debug_traceBlockByHash",
        "eth_getBlockReceipts",
        "debug_getRawBlock",
    ] {
        assert_eq!(
            decide(method, json!([hash(1000), "0x0"])),
            Gate::Refuse(1000),
            "{method}"
        );
        assert_eq!(
            decide(method, json!([hash(800), "0x0"])),
            Gate::Refuse(800),
            "{method}"
        );
    }
    assert_eq!(
        decide("eth_getBlockReceipts", json!([{"blockHash": hash(1000)}])),
        Gate::Refuse(1000)
    );
    assert_eq!(
        decide("eth_getLogs", json!([{"blockHash": hash(1000)}])),
        Gate::Refuse(1000)
    );
    // Headers are real; state is real from H.
    assert_eq!(
        decide("eth_getHeaderByHash", json!([hash(745)])),
        Gate::Pass
    );
    assert_eq!(
        decide("eth_getBalance", json!([who, {"blockHash": hash(1000)}])),
        Gate::Pass
    );
    assert_eq!(
        decide("eth_getBalance", json!([who, {"blockHash": hash(999)}])),
        Gate::Refuse(999)
    );
    assert_eq!(
        decide("eth_call", json!([{"to": who}, hash(999)])),
        Gate::Refuse(999)
    );
    // Hashes the init did not index (H+1 onward, or unknown) pass.
    let other = B256::repeat_byte(0xab);
    assert_eq!(
        decide("eth_getBlockByHash", json!([other, false])),
        Gate::Pass
    );
    assert_eq!(
        decide("eth_getLogs", json!([{"blockHash": other}])),
        Gate::Pass
    );
    // Unfilled (a genesis-synced node never fills it): nothing is known.
    let raw = serde_json::value::to_raw_value(&json!([hash(1000), false])).unwrap();
    assert_eq!(
        gate(
            "eth_getBlockByHash",
            Some(&raw),
            &bounds(),
            &SnapshotHashes::default()
        ),
        Gate::Pass
    );
}

#[test]
fn the_bounds_follow_the_snapshot() {
    assert_eq!(
        bounds(),
        SnapshotBounds {
            number: 1001,
            hash: B256::repeat_byte(0xab),
            state_from: 1000,
            headers_from: 745,
        }
    );
    assert_eq!(SnapshotBounds::at(10, B256::ZERO).headers_from, 1);
}

#[test]
fn requests_below_their_kind_are_refused() {
    // Headers: real from 745.
    assert_eq!(
        decide("eth_getHeaderByNumber", json!(["0x2e8"])),
        Gate::Refuse(744)
    );
    assert_eq!(
        decide("eth_getHeaderByNumber", json!(["0x2e9"])),
        Gate::Pass
    );
    assert_eq!(
        decide("debug_getRawHeader", json!(["0x1"])),
        Gate::Refuse(1)
    );
    // Blocks: from H+1; H itself has no body.
    assert_eq!(
        decide("eth_getBlockByNumber", json!(["0x3e8", false])),
        Gate::Refuse(1000)
    );
    assert_eq!(
        decide("eth_getBlockByNumber", json!(["0x3e9", false])),
        Gate::Pass
    );
    assert_eq!(
        decide("eth_getBlockReceipts", json!(["0x5"])),
        Gate::Refuse(5)
    );
    // State: from H.
    let who = "0x0000000000000000000000000000000000000001";
    assert_eq!(
        decide("eth_getBalance", json!([who, "0x3e7"])),
        Gate::Refuse(999)
    );
    assert_eq!(decide("eth_getBalance", json!([who, "0x3e8"])), Gate::Pass);
    assert_eq!(
        decide("eth_getStorageAt", json!([who, "0x0", "0x3e7"])),
        Gate::Refuse(999)
    );
    assert_eq!(
        decide("eth_call", json!([{"to": who}, {"blockNumber": "0x10"}])),
        Gate::Refuse(16)
    );
    // Tags, hashes the init did not index, and omitted blocks pass.
    assert_eq!(decide("eth_getBalance", json!([who, "latest"])), Gate::Pass);
    assert_eq!(decide("eth_getBalance", json!([who])), Gate::Pass);
    assert_eq!(
        decide("eth_call", json!([{"to": who}, {"blockHash": B256::ZERO}])),
        Gate::Pass
    );
    // Logs: a range starting (or ending) below H+1, including fromBlock 0.
    assert_eq!(
        decide(
            "eth_getLogs",
            json!([{"fromBlock": "0x0", "toBlock": "latest"}])
        ),
        Gate::Refuse(0)
    );
    assert_eq!(
        decide("eth_getLogs", json!([{"fromBlock": "0x3e9"}])),
        Gate::Pass
    );
    assert_eq!(
        decide("eth_getLogs", json!([{"blockHash": B256::ZERO}])),
        Gate::Pass
    );
    // Unrelated methods pass.
    assert_eq!(decide("eth_chainId", json!([])), Gate::Pass);
}

#[test]
fn a_log_filter_is_refused_when_it_is_installed() {
    // Same rule as eth_getLogs: both ends and the block hash.
    for (params, want) in [
        (
            json!([{"fromBlock": "0x3e8", "toBlock": "0x3f0"}]),
            Gate::Refuse(1000),
        ),
        (
            json!([{"fromBlock": "0x3e9", "toBlock": "0x3f0"}]),
            Gate::Pass,
        ),
        (json!([{"fromBlock": "0x1"}]), Gate::Refuse(1)),
        (json!([{"fromBlock": "0x0"}]), Gate::Refuse(0)),
        (json!([{"toBlock": "0x10"}]), Gate::Refuse(16)),
        (json!([{"blockHash": hash(1000)}]), Gate::Refuse(1000)),
        (json!([{}]), Gate::Pass),
        (json!([{"fromBlock": "latest"}]), Gate::Pass),
    ] {
        assert_eq!(
            decide("eth_newFilter", params.clone()),
            want,
            "eth_newFilter {params}"
        );
        assert_eq!(
            decide("eth_getLogs", params.clone()),
            want,
            "eth_getLogs {params}"
        );
    }
    assert_eq!(
        decide(
            "eth_newFilter",
            json!([{"fromBlock": "earliest", "toBlock": "0x3f0"}])
        ),
        Gate::Rewrite(json!([{"fromBlock": "0x3e9", "toBlock": "0x3f0"}]))
    );
    // Filters read by id carry no range; the range was checked at install.
    for method in [
        "eth_getFilterLogs",
        "eth_getFilterChanges",
        "eth_uninstallFilter",
    ] {
        assert_eq!(decide(method, json!(["0x1"])), Gate::Pass, "{method}");
    }
}

#[test]
fn a_trace_filter_range_below_the_first_body_is_refused() {
    for (params, want) in [
        (
            json!([{"fromBlock": "0x3e8", "toBlock": "0x3f0"}]),
            Gate::Refuse(1000),
        ),
        (
            json!([{"fromBlock": "0x3e9", "toBlock": "0x3f0"}]),
            Gate::Pass,
        ),
        (json!([{"fromBlock": "0x3e9"}]), Gate::Pass),
        // Block 0 has no gap-free range to the first body.
        (
            json!([{"fromBlock": "0x0", "toBlock": "0x3f0"}]),
            Gate::Refuse(0),
        ),
        (json!([{"fromBlock": "0x2e9"}]), Gate::Refuse(745)),
        (json!([{"toBlock": "0x3e8"}]), Gate::Refuse(1000)),
        // Quantities in the other spellings a client may send.
        (json!([{"fromBlock": 999}]), Gate::Refuse(999)),
        (json!([{"fromBlock": "999"}]), Gate::Refuse(999)),
        (json!([{"fromBlock": 1001}]), Gate::Pass),
        // Both ends omitted: `latest`.
        (json!([{}]), Gate::Pass),
        (
            json!([{"fromAddress": ["0x0000000000000000000000000000000000000001"]}]),
            Gate::Pass,
        ),
        (json!([{"fromBlock": null}]), Gate::Pass),
        // The server ignores the hash and traces `latest`; a hash below the
        // first body is refused all the same.
        (json!([{"blockHash": hash(1000)}]), Gate::Refuse(1000)),
        (json!([{"blockHash": hash(1200)}]), Gate::Pass),
    ] {
        assert_eq!(decide("trace_filter", params.clone()), want, "{params}");
    }
    // Not a trace filter for the server either: refused, never forwarded.
    for params in [
        json!([{"fromBlock": "earliest"}]),
        json!([{"fromBlock": "0xzz"}]),
        json!([{"fromBlock": "0x5", "unknown": 1}]),
        json!(["0x1"]),
        json!([null]),
    ] {
        assert!(
            matches!(decide("trace_filter", params.clone()), Gate::Invalid(_)),
            "{params}"
        );
    }
}

/// Review M1: every spelling the server reads as a block below the snapshot
/// is refused, whatever its case, prefix, padding or radix.
#[test]
fn the_spellings_the_server_accepts_are_gated() {
    // A quantity padded with zeros to the length of a hash: block 5.
    let padded = format!("0x{:064x}", 5);
    for method in ["eth_getLogs", "eth_newFilter"] {
        for (block, want) in [
            (json!("0X5"), Gate::Refuse(5)),
            (json!("0X3E8"), Gate::Refuse(1000)),
            (json!(padded), Gate::Refuse(5)),
            (json!("0x0000000000000005"), Gate::Refuse(5)),
        ] {
            for field in ["fromBlock", "toBlock"] {
                assert_eq!(
                    decide(method, json!([{ field: block }])),
                    want,
                    "{method} {field} {block}"
                );
            }
        }
        // `earliest` in any case is mapped to the first block with a body.
        for tag in ["Earliest", "EARLIEST", "eArLiEsT"] {
            assert_eq!(
                decide(method, json!([{"fromBlock": tag, "toBlock": "0x3f0"}])),
                Gate::Rewrite(json!([{"fromBlock": "0x3e9", "toBlock": "0x3f0"}])),
                "{method} {tag}"
            );
        }
        for tag in ["Latest", "PENDING", "Safe", "FINALIZED"] {
            assert_eq!(
                decide(method, json!([{"fromBlock": tag}])),
                Gate::Pass,
                "{method} {tag}"
            );
        }
        // What the server's filter type rejects is refused here.
        for filter in [
            json!({"fromBlock": "5"}),
            json!({"fromBlock": "0x_5"}),
            json!({"fromBlock": "0x+5"}),
            json!({"fromBlock": 5}),
            json!({"fromBlock": "first"}),
            json!({"fromBlock": "0x5", "blockHash": hash(1200)}),
            json!("0x5"),
            json!(null),
        ] {
            assert!(
                matches!(decide(method, json!([filter])), Gate::Invalid(_)),
                "{method} {filter}"
            );
        }
    }
    // trace_filter reads its range as plain quantities.
    for (block, number) in [
        (json!("0X5"), 5),
        (json!("0x_5"), 5),
        (json!("0o5"), 5),
        (json!("0b101"), 5),
        (json!("5_"), 5),
        (json!("5"), 5),
        (json!(5), 5),
        (json!(padded), 5),
        (json!("0X3E8"), 1000),
    ] {
        for field in ["fromBlock", "toBlock"] {
            let params = json!([{ field: block }]);
            // Only a spelling the server reads is a block; the others are
            // refused as unreadable. Neither is ever forwarded.
            let read = serde_json::from_value::<alloy_rpc_types_trace::filter::TraceFilter>(
                params[0].clone(),
            );
            match decide("trace_filter", params.clone()) {
                Gate::Refuse(requested) => {
                    assert!(read.is_ok(), "{params}");
                    assert_eq!(requested, number, "{params}");
                }
                Gate::Invalid(_) => assert!(read.is_err(), "{params}"),
                other => panic!("{params} is forwarded: {other:?}"),
            }
        }
    }
    // The spellings the review measured are read as block 5 and refused.
    for block in ["0X5", "0x_5", "0o5", "0b101", "5_"] {
        assert_eq!(
            decide("trace_filter", json!([{"fromBlock": block}])),
            Gate::Refuse(5),
            "{block}"
        );
    }
    // Block parameters outside a filter: tags and prefixes in any case.
    let who = "0x0000000000000000000000000000000000000001";
    assert_eq!(
        decide("eth_getBlockByNumber", json!(["0X3E8", false])),
        Gate::Refuse(1000)
    );
    assert_eq!(
        decide("eth_getBlockByNumber", json!([padded, false])),
        Gate::Refuse(5)
    );
    assert_eq!(
        decide("eth_getBlockByNumber", json!(["Earliest", false])),
        Gate::Rewrite(json!(["0x3e9", false]))
    );
    assert_eq!(
        decide("eth_getBalance", json!([who, "0X5"])),
        Gate::Refuse(5)
    );
    assert_eq!(
        decide("eth_getBalance", json!([who, {"blockNumber": "0X5"}])),
        Gate::Refuse(5)
    );
    assert_eq!(
        decide("eth_getBalance", json!([who, "EARLIEST"])),
        Gate::Rewrite(json!([who, "0x3e8"]))
    );
    assert_eq!(
        decide("eth_getBalance", json!([who, {"blockNumber": "Earliest"}])),
        Gate::Rewrite(json!([who, {"blockNumber": "0x3e8"}]))
    );
    assert_eq!(decide("eth_getBalance", json!([who, "LATEST"])), Gate::Pass);
    assert_eq!(decide("eth_getBalance", json!([who, null])), Gate::Pass);
    assert_eq!(decide("eth_getBalance", json!([who])), Gate::Pass);
    // A block the gate cannot read is refused, not passed.
    for block in [
        json!("5"),
        json!(5),
        json!("0x_5"),
        json!("first"),
        json!(true),
        json!({"blockNumber": "0x5", "blockHash": hash(1200)}),
        json!({"number": "0x5"}),
    ] {
        assert!(
            matches!(
                decide("eth_getBalance", json!([who, block])),
                Gate::Invalid(_)
            ),
            "eth_getBalance {block}"
        );
        assert!(
            matches!(
                decide("eth_getBlockByNumber", json!([block, false])),
                Gate::Invalid(_)
            ),
            "eth_getBlockByNumber {block}"
        );
    }
}

/// Review N1: the server reads the declared parameters one by one and never
/// looks past them, so parameters that do not parse as a whole are refused,
/// not forwarded.
#[test]
fn parameters_that_do_not_parse_as_a_whole_are_refused() {
    let who = "0x0000000000000000000000000000000000000001";
    let below = hash(1000);
    for (method, params) in [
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
            format!(r#"["{below:?}", false, 1e999]"#),
        ),
        (
            "eth_getBlockByNumber",
            r#"["latest", false, 1e999]"#.to_owned(),
        ),
    ] {
        let raw = RawValue::from_string(params.clone()).expect("valid JSON syntax");
        assert!(
            matches!(
                gate(method, Some(&raw), &bounds(), &hashes()),
                Gate::Invalid(_)
            ),
            "{method} {params}"
        );
    }
    // A method the gate does not read keeps such parameters.
    let raw = RawValue::from_string("[1e999]".to_owned()).unwrap();
    assert_eq!(
        gate("eth_chainId", Some(&raw), &bounds(), &hashes()),
        Gate::Pass
    );
}

/// Review M2: named parameters are refused on every gated method; the
/// methods the gate does not read keep them.
#[test]
fn named_parameters_are_refused_on_gated_methods() {
    for (method, params) in [
        ("eth_newFilter", json!({"filter": {"fromBlock": "0x5"}})),
        ("eth_getLogs", json!({"filter": {"fromBlock": "0x5"}})),
        ("eth_getLogs", json!({"filter": {}})),
        ("trace_filter", json!({"filter": {"fromBlock": "0x5"}})),
        (
            "eth_getBlockByNumber",
            json!({"number": "0x5", "full": false}),
        ),
        (
            "eth_getBalance",
            json!({"address": "0x0000000000000000000000000000000000000001", "block_number": "0x5"}),
        ),
        ("eth_call", json!({"request": {}, "block_number": "0x5"})),
    ] {
        match decide(method, params.clone()) {
            Gate::Invalid(message) => assert!(message.contains("named"), "{message}"),
            other => panic!("{method} {params}: {other:?}"),
        }
    }
    // No parameters at all are not named parameters.
    assert_eq!(decide("eth_getLogs", json!({})), Gate::Pass);
    assert_eq!(decide("eth_getLogs", json!(null)), Gate::Pass);
    // Not gated: untouched.
    assert_eq!(
        decide("eth_getFilterLogs", json!({"id": "0x1"})),
        Gate::Pass
    );
    assert_eq!(decide("eth_chainId", json!({"x": 1})), Gate::Pass);
}

#[test]
fn genesis_is_served_but_not_its_state() {
    assert_eq!(
        decide("eth_getBlockByNumber", json!(["0x0", true])),
        Gate::Pass
    );
    assert_eq!(decide("eth_getHeaderByNumber", json!(["0x0"])), Gate::Pass);
    let who = "0x0000000000000000000000000000000000000001";
    assert_eq!(
        decide("eth_getBalance", json!([who, "0x0"])),
        Gate::Refuse(0)
    );
}

#[test]
fn earliest_maps_to_the_lowest_block_of_the_kind() {
    assert_eq!(
        decide("eth_getHeaderByNumber", json!(["earliest"])),
        Gate::Rewrite(json!(["0x2e9"]))
    );
    assert_eq!(
        decide("eth_getBlockByNumber", json!(["earliest", false])),
        Gate::Rewrite(json!(["0x3e9", false]))
    );
    let who = "0x0000000000000000000000000000000000000001";
    assert_eq!(
        decide("eth_getBalance", json!([who, "earliest"])),
        Gate::Rewrite(json!([who, "0x3e8"]))
    );
    assert_eq!(
        decide(
            "eth_call",
            json!([{"to": who}, {"blockNumber": "earliest"}])
        ),
        Gate::Rewrite(json!([{"to": who}, {"blockNumber": "0x3e8"}]))
    );
    assert_eq!(
        decide(
            "eth_getLogs",
            json!([{"fromBlock": "earliest", "toBlock": "latest"}])
        ),
        Gate::Rewrite(json!([{"fromBlock": "0x3e9", "toBlock": "latest"}]))
    );
}

/// A server whose `eth_getBlockByNumber` and `eth_getBalance` echo their
/// parameters, behind the layer.
async fn server(bounds: SnapshotBounds) -> (String, ServerHandle) {
    let mut module = RpcModule::new(());
    for method in ["eth_getBlockByNumber", "eth_getBalance"] {
        module
            .register_method(method, |params, _, _| params.parse::<Value>())
            .unwrap();
    }
    let server = Server::builder()
        .set_rpc_middleware(RpcServiceBuilder::new().layer(Cp1SnapshotLayer::new(bounds)))
        .build("127.0.0.1:0")
        .await
        .unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    (url, server.start(module))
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

#[tokio::test]
async fn the_layer_answers_refuses_and_rewrites() {
    let (url, _handle) = server(bounds()).await;
    let lowest = post(&url, call(1, LOWEST_AVAILABLE_BLOCK_METHOD, json!([]))).await;
    assert_eq!(
        lowest["result"],
        json!({
            "number": "0x3e9",
            "hash": B256::repeat_byte(0xab),
            "stateFrom": "0x3e8",
            "headersFrom": "0x2e9",
        })
    );

    let refused = post(&url, call(2, "eth_getBlockByNumber", json!(["0x5", false]))).await;
    assert_eq!(refused["error"]["code"], BELOW_SNAPSHOT_CODE);
    // Review N1, single and as a batch entry: answered, never forwarded.
    let unread =
        r#"{"jsonrpc":"2.0","id":1,"method":"eth_getLogs","params":[{"fromBlock":"0x5"}, 1e999]}"#;
    let answer = post_text(&url, unread).await;
    assert_eq!(
        answer["error"]["code"],
        jsonrpsee::types::error::INVALID_PARAMS_CODE,
        "{answer}"
    );
    let answer = post_text(&url, &format!("[{unread}]")).await;
    assert_eq!(
        answer[0]["error"]["code"],
        jsonrpsee::types::error::INVALID_PARAMS_CODE,
        "{answer}"
    );
    assert_eq!(refused["error"]["message"], BELOW_SNAPSHOT_MESSAGE);
    assert_eq!(
        refused["error"]["data"],
        json!({
            "requested": "0x5",
            "lowestAvailableBlock": "0x3e9",
            "stateFrom": "0x3e8",
            "headersFrom": "0x2e9",
        })
    );

    let rewritten = post(
        &url,
        call(3, "eth_getBlockByNumber", json!(["earliest", false])),
    )
    .await;
    assert_eq!(rewritten["result"], json!(["0x3e9", false]));

    // In a batch: the same answers, in order, beside a call that passes.
    let who = "0x0000000000000000000000000000000000000001";
    let answers = post(
        &url,
        json!([
            call(4, "eth_getBalance", json!([who, "latest"])),
            call(5, "eth_getBalance", json!([who, "0x1"])),
            call(6, "eth_getBalance", json!([who, "earliest"])),
            call(7, LOWEST_AVAILABLE_BLOCK_METHOD, json!([])),
        ]),
    )
    .await;
    assert_eq!(answers[0]["result"], json!([who, "latest"]));
    assert_eq!(answers[1]["error"]["code"], BELOW_SNAPSHOT_CODE);
    assert_eq!(answers[2]["result"], json!([who, "0x3e8"]));
    assert_eq!(answers[3]["result"]["number"], "0x3e9");
}

#[tokio::test]
async fn a_genesis_synced_node_reports_zero_and_gates_nothing() {
    let genesis = B256::repeat_byte(0x9e);
    let (url, _handle) = server(SnapshotBounds::genesis(genesis)).await;
    let lowest = post(&url, call(1, LOWEST_AVAILABLE_BLOCK_METHOD, json!([]))).await;
    // hash is always hash(number): the genesis hash, never a zero sentinel.
    assert_eq!(
        lowest["result"],
        json!({"number": "0x0", "hash": genesis, "stateFrom": "0x0", "headersFrom": "0x0"})
    );
    let passed = post(
        &url,
        call(2, "eth_getBlockByNumber", json!(["earliest", false])),
    )
    .await;
    assert_eq!(passed["result"], json!(["earliest", false]));
}
