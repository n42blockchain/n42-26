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
    gate(method, Some(&raw), &bounds())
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
    // Tags, hashes and omitted blocks pass.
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let body = body.to_string();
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
