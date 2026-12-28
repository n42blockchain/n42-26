//! The Engine API suites against the node program itself: one start per case
//! as an execution layer alone (`N42_ETHEREUM_EL=1`), driven over HTTP with a
//! JWT, as Hive does.

use super::{Refusals, genesis, state, text};
use alloy_primitives::B256;
use alloy_rpc_types_engine::{Claims, JwtSecret};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{Read, Write},
    net::TcpStream,
    process::{Child, Command, Stdio},
    sync::Mutex,
    time::{Duration, Instant},
};

/// Port pairs (HTTP, Engine API) not in use, from `N42_EEST_PORT` on.
static PORTS: Mutex<Vec<u16>> = Mutex::new(Vec::new());

/// Fills the port list for the workers of a suite.
pub fn ports(workers: u16) {
    let first: u16 = std::env::var("N42_EEST_PORT").map_or(24130, |p| p.parse().expect("a port"));
    *PORTS.lock().expect("ports") = (0..workers).map(|i| first + 2 * i).collect();
}

struct Node {
    child: Child,
    port: u16,
    jwt: JwtSecret,
    dir: tempfile::TempDir,
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        PORTS.lock().expect("ports").push(self.port);
    }
}

/// The result of a call, or its error code and message.
type Answer = Result<Value, (i64, String)>;

impl Node {
    fn start(case: &Value) -> Result<Self, String> {
        let pre = state(&case["pre"]);
        let header = &case["genesisBlockHeader"];
        let genesis = genesis(text(&case["network"]), &case["config"], header, &pre)?;
        let dir = tempfile::tempdir().expect("a directory");
        let path = |name: &str| dir.path().join(name);
        let written = serde_json::to_vec(&genesis).expect("genesis");
        std::fs::write(path("genesis.json"), written).expect("genesis.json");
        let jwt = JwtSecret::random();
        std::fs::write(path("jwt"), alloy_primitives::hex::encode(jwt.as_bytes())).expect("jwt");
        let log = std::fs::File::create(path("log")).expect("log");
        let port = PORTS.lock().expect("ports").pop().expect("a free port");
        let program = std::env::var("N42_EEST_NODE").expect("N42_EEST_NODE names the node program");
        let child = Command::new(program)
            .current_dir(dir.path())
            .env("N42_ETHEREUM_EL", "1")
            .env("RUST_LOG", "warn")
            .arg("node")
            .args(["--chain".as_ref(), path("genesis.json").as_os_str()])
            .args(["--datadir".as_ref(), path("data").as_os_str()])
            .args(["--authrpc.jwtsecret".as_ref(), path("jwt").as_os_str()])
            .args(["--http", "--http.api", "eth,net,web3,txpool"])
            .args(["--http.port", &port.to_string()])
            .args(["--authrpc.port", &(port + 1).to_string()])
            .args(["--disable-discovery", "--addr", "127.0.0.1", "--port", "0"])
            .args(["--ipcdisable", "--debug.startup-sync-state-idle"])
            .args(["--log.file.max-files", "0", "--color", "never"])
            .stdin(Stdio::null())
            .stdout(log.try_clone().expect("log"))
            .stderr(log)
            .spawn()
            .map_err(|error| format!("the node program: {error}"))?;
        let mut node = Self {
            child,
            port,
            jwt,
            dir,
        };
        let begin = Instant::now();
        loop {
            if TcpStream::connect(("127.0.0.1", port)).is_ok()
                && TcpStream::connect(("127.0.0.1", port + 1)).is_ok()
            {
                break;
            }
            let ended = node.child.try_wait().expect("the node's status");
            if ended.is_some() || begin.elapsed() > Duration::from_secs(60) {
                let log = std::fs::read_to_string(node.dir.path().join("log")).unwrap_or_default();
                return Err(format!("the node did not start: {ended:?} {log}"));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let first = node.eth("eth_getBlockByNumber", json!(["0x0", false]))?;
        if first["hash"] != header["hash"] {
            return Err(format!(
                "genesis hash {} expected {}",
                first["hash"], header["hash"]
            ));
        }
        Ok(node)
    }

    fn post(&self, engine: bool, method: &str, params: Value) -> Answer {
        let port = self.port + u16::from(engine);
        let body =
            json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
        let token = self
            .jwt
            .encode(&Claims::with_current_timestamp())
            .expect("a token");
        let request = format!(
            "POST / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n\
             Authorization: Bearer {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the node answers");
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .expect("a timeout");
        stream.write_all(request.as_bytes()).expect("sent");
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).expect("an answer");
        let answer = String::from_utf8(answer).expect("text");
        let (head, body) = answer.split_once("\r\n\r\n").expect("a header");
        let mut answer: Value = serde_json::from_str(body)
            .unwrap_or_else(|error| panic!("{method}: {error}: {head} {body}"));
        match answer.get("error") {
            Some(error) => Err((error["code"].as_i64().expect("a code"), error.to_string())),
            None => Ok(answer["result"].take()),
        }
    }

    fn engine(&self, method: &str, version: &Value, params: Value) -> Answer {
        self.post(true, &format!("engine_{method}V{}", text(version)), params)
    }

    fn eth(&self, method: &str, params: Value) -> Result<Value, String> {
        self.post(false, method, params)
            .map_err(|(_, error)| format!("{method}: {error}"))
    }

    fn block_hash(&self, at: &str) -> Result<Value, String> {
        Ok(self.eth("eth_getBlockByNumber", json!([at, false]))?["hash"].clone())
    }
}

/// A forkchoice request without payload attributes, safe and finalized unset.
fn choose(head: &Value) -> Value {
    let state = json!({
        "headBlockHash": head, "safeBlockHash": B256::ZERO, "finalizedBlockHash": B256::ZERO,
    });
    json!([state, null])
}

/// Whether `answer` to a payload on `head` is the one `call` expects; what was
/// expected and said of a refused one.
fn judge(call: &Value, answer: &Answer, head: &Value) -> Result<Option<(String, String)>, String> {
    if let Some(code) = call.get("errorCode") {
        let want: i64 = code
            .as_i64()
            .unwrap_or_else(|| text(code).parse().expect("a code"));
        return match answer {
            Err((got, error)) if *got == want => Ok(Some((format!("error {want}"), error.clone()))),
            other => Err(format!("{other:?}, expected error {want}")),
        };
    }
    let answer = answer.as_ref().map_err(|(_, error)| error.clone())?;
    let valid = &answer["latestValidHash"];
    let Some(expected) = call.get("validationError") else {
        if answer["status"] != "VALID" || *valid != call["params"][0]["blockHash"] {
            return Err(format!("{answer}, expected VALID"));
        }
        return Ok(None);
    };
    let expected = text(expected);
    // The parent, or null where the hash over the parameters itself is wrong.
    if answer["status"] != "INVALID" || (valid != head && !valid.is_null()) {
        return Err(format!("{answer}, expected {expected} on {head}"));
    }
    let kind = if valid.is_null() { " (null)" } else { "" };
    let said = answer["validationError"].to_string();
    Ok(Some((format!("{expected}{kind}"), said)))
}

/// `blockchain_tests_engine`: the raw parameters of each call, the status or
/// the error code, and the forkchoice after each valid payload.
pub fn payloads(case: &Value, refusals: &mut Refusals) -> Result<(), String> {
    let node = Node::start(case)?;
    let mut head = case["genesisBlockHeader"]["hash"].clone();
    for (index, call) in case["engineNewPayloads"]
        .as_array()
        .expect("payloads")
        .iter()
        .enumerate()
    {
        let params = call["params"].clone();
        let answer = node.engine("newPayload", &call["newPayloadVersion"], params);
        let refused =
            judge(call, &answer, &head).map_err(|error| format!("payload {index}: {error}"))?;
        if super::control() {
            let mut altered = call.clone();
            let fields = altered.as_object_mut().expect("a call");
            if refused.is_some() {
                fields.remove("errorCode");
                fields.remove("validationError");
            } else {
                fields.insert("validationError".into(), json!("altered"));
            }
            if judge(&altered, &answer, &head).is_ok() {
                return Err(format!("control: payload {index}, altered, was not caught"));
            }
        }
        if refused.is_some() {
            refusals.extend(refused);
            continue;
        }
        let hash = &call["params"][0]["blockHash"];
        let version = &call["forkchoiceUpdatedVersion"];
        let chosen = node
            .engine("forkchoiceUpdated", version, choose(hash))
            .map_err(|(_, error)| format!("forkchoice {index}: {error}"))?;
        if chosen["payloadStatus"]["status"] != "VALID" {
            return Err(format!("forkchoice {index}: {chosen}"));
        }
        head = hash.clone();
    }
    let latest = node.block_hash("latest")?;
    if latest != case["lastblockhash"] {
        return Err(format!(
            "latest {latest} expected {}",
            case["lastblockhash"]
        ));
    }
    Ok(())
}

/// The step with every expected value changed, for the control.
fn altered(step: &Value) -> Value {
    fn all(value: &mut Value, to: &Value) {
        match value {
            Value::Object(fields) => fields.values_mut().for_each(|field| all(field, to)),
            Value::Array(items) => items.iter_mut().for_each(|item| all(item, to)),
            value => *value = to.clone(),
        }
    }
    let mut step = step.clone();
    let (fields, to): (&[_], _) = match text(&step["type"]) {
        "newPayload" | "forkchoiceUpdated" => {
            for want in step["expect"].as_array_mut().expect("answers") {
                for field in ["id", "status", "errorCode"] {
                    if let Some(value) = want.get_mut(field) {
                        *value = json!("altered");
                    }
                }
            }
            return step;
        }
        "assertTxStatus" => (&["expect"], json!("altered")),
        "getPayload" => (&["parent"], json!("zero")),
        "assertHead" => (&["latest", "safe", "finalized"], json!("zero")),
        "assertReceipt" => (&["block"], json!("zero")),
        "assertState" => (&["accounts"], json!("altered")),
        "assertCanonical" | "assertLogs" => (&["blocks"], json!("zero")),
        other => panic!("no control for {other}"),
    };
    for field in fields {
        if let Some(value) = step.get_mut(*field) {
            all(value, &to);
        }
    }
    if step["type"] == "assertReceipt" {
        step["block"] = to;
    } else if step["type"] == "assertLogs" {
        step["blocks"].as_array_mut().expect("blocks").push(to);
    }
    step
}

struct Reorg<'a> {
    case: &'a Value,
    node: Node,
    /// The parameters of `engine_newPayload` and its version by block name:
    /// the case's blocks and the payloads the node built.
    blocks: HashMap<String, (Value, Value)>,
    /// The last `payloadId` and the beacon root it was asked with.
    building: (Value, Value),
}

/// `blockchain_tests_engine_reorg`: the steps in order. Where the case allows
/// several answers, the steps of the one given follow.
pub fn reorg(case: &Value, _: &mut Refusals) -> Result<(), String> {
    let blocks = case["blocks"].as_object().expect("blocks").iter();
    let blocks = blocks.map(|(name, block)| {
        let payload = &block["payload"];
        let version = payload["newPayloadVersion"].clone();
        (name.clone(), (payload["params"].clone(), version))
    });
    let mut run = Reorg {
        case,
        node: Node::start(case)?,
        blocks: blocks.collect(),
        building: Default::default(),
    };
    run.steps(&case["steps"], "")
}

impl Reorg<'_> {
    fn hash(&self, name: &Value) -> Value {
        match text(name) {
            "null" => Value::Null,
            "zero" => json!(B256::ZERO),
            "genesis" => self.case["genesisBlockHeader"]["hash"].clone(),
            name => self.blocks[name].0[0]["blockHash"].clone(),
        }
    }

    /// The raw bytes and the hash of a transaction named by block and index.
    fn transaction(&self, tx: &Value) -> (Value, Value) {
        let index = super::number(&tx["index"]) as usize;
        let raw = self.blocks[text(&tx["block"])].0[0]["transactions"][index].clone();
        let hash = alloy_primitives::keccak256(super::bytes(&raw));
        (raw, json!(hash))
    }

    fn steps(&mut self, steps: &Value, at: &str) -> Result<(), String> {
        for (index, step) in steps.as_array().expect("steps").iter().enumerate() {
            let at = format!("{at}/{index}");
            let kind = text(&step["type"]);
            if super::control()
                && (kind.starts_with("assert") || kind == "getPayload")
                && self.step(&altered(step)).is_ok()
            {
                return Err(format!(
                    "control: step {at} {kind}, altered, was not caught"
                ));
            }
            let next = self
                .step(step)
                .map_err(|error| format!("step {at} {}: {error}", step["type"]))?;
            if let Some(id) = next {
                self.steps(&step["branches"][text(&id)], &format!("{at} {id}"))?;
            }
        }
        Ok(())
    }

    /// The id of the first expected answer that `answer` is.
    fn expected(&self, step: &Value, answer: &Answer) -> Result<Value, String> {
        for want in step["expect"].as_array().expect("answers") {
            let is = match answer {
                Err((code, _)) => want
                    .get("errorCode")
                    .is_some_and(|w| text(w) == code.to_string()),
                Ok(answer) => {
                    let status = answer.get("payloadStatus").unwrap_or(answer);
                    let same = want.get("status") == status.get("status");
                    let valid = want
                        .get("latestValidHash")
                        .is_none_or(|w| self.hash(w) == status["latestValidHash"]);
                    let reason = want.get("validationError").is_none()
                        || !status["validationError"].is_null();
                    let id = want
                        .get("payloadId")
                        .is_none_or(|w| (w == "null") == answer["payloadId"].is_null());
                    let moved = match want.get("headMoved") {
                        Some(moved) if same => {
                            let head = self.hash(&step["head"]);
                            json!(self.node.block_hash("latest")? == head) == *moved
                        }
                        _ => true,
                    };
                    same && valid && reason && id && moved
                }
            };
            if is {
                if super::control()
                    && step["expect"][0]["id"] != "altered"
                    && self.expected(&altered(step), answer).is_ok()
                {
                    return Err("control: altered answers were not caught".into());
                }
                return Ok(want["id"].clone());
            }
        }
        Err(format!("{answer:?}, expected {}", step["expect"]))
    }

    /// Runs one step; the id of the answer where branches follow.
    fn step(&mut self, step: &Value) -> Result<Option<Value>, String> {
        let same = |got: &Value, want: &Value, what: &str| {
            (got == want)
                .then_some(None)
                .ok_or(format!("{what}: {got} expected {want}"))
        };
        match text(&step["type"]) {
            "newPayload" => {
                let (params, version) = self.blocks[text(&step["block"])].clone();
                let answer = self.node.engine("newPayload", &version, params);
                let id = self.expected(step, &answer)?;
                Ok(step["branches"].get(text(&id)).is_some().then_some(id))
            }
            "forkchoiceUpdated" => {
                let state = json!({
                    "headBlockHash": self.hash(&step["head"]),
                    "safeBlockHash": self.hash(&step["safe"]),
                    "finalizedBlockHash": self.hash(&step["finalized"]),
                });
                let attributes = step.get("payloadAttributes").cloned().unwrap_or_default();
                let root = attributes["parentBeaconBlockRoot"].clone();
                let params = json!([state, attributes]);
                let answer = self
                    .node
                    .engine("forkchoiceUpdated", &step["version"], params);
                let id = self.expected(step, &answer)?;
                if let Ok(answer) = answer {
                    self.building = (answer["payloadId"].clone(), root);
                }
                Ok(Some(id))
            }
            "getPayload" => {
                let (id, root) = self.building.clone();
                let built = self
                    .node
                    .engine("getPayload", &step["version"], json!([id]))
                    .map_err(|(_, error)| error)?;
                let version = super::number(&json!(format!("0x{}", text(&step["version"]))));
                let payload = &built["executionPayload"];
                let has = |tx: &Value| {
                    let raw = self.transaction(tx).0;
                    let txs = payload["transactions"].as_array().expect("transactions");
                    txs.contains(&raw)
                };
                for tx in step["transactionsInclude"].as_array().expect("a list") {
                    if !has(tx) {
                        return Err(format!("the payload lacks {tx}: {payload}"));
                    }
                }
                for tx in step["transactionsExclude"].as_array().expect("a list") {
                    if has(tx) {
                        return Err(format!("the payload has {tx}"));
                    }
                }
                let parent = self.hash(&step["parent"]);
                same(&payload["parentHash"], &parent, "parent")?;
                // Osaka changed getPayload alone: V5 there goes with newPayloadV4.
                let version = if version >= 5 { version - 1 } else { version };
                let params = match version {
                    1 | 2 => json!([payload]),
                    3 => json!([payload, [], root]),
                    _ => json!([payload, [], root, built["executionRequests"]]),
                };
                let name = text(&step["bind"]).to_owned();
                self.blocks
                    .insert(name, (params, json!(version.to_string())));
                Ok(None)
            }
            "assertHead" => {
                for tag in ["latest", "safe", "finalized"] {
                    if let Some(name) = step.get(tag) {
                        same(&self.node.block_hash(tag)?, &self.hash(name), tag)?;
                    }
                }
                Ok(None)
            }
            "assertCanonical" => {
                for (number, name) in step["blocks"].as_object().expect("blocks") {
                    let want = if name.is_null() {
                        Value::Null
                    } else {
                        self.hash(name)
                    };
                    same(&self.node.block_hash(number)?, &want, number)?;
                }
                Ok(None)
            }
            "assertState" => {
                let at = match text(&step["at"]) {
                    "latest" => json!("latest"),
                    _ => json!({ "blockHash": self.hash(&step["at"]) }),
                };
                for (who, account) in step["accounts"].as_object().expect("accounts") {
                    for (key, want) in account.as_object().expect("an account") {
                        let ask = |method: &str| self.node.eth(method, json!([who, at]));
                        match key.as_str() {
                            "balance" => same(&ask("eth_getBalance")?, want, who)?,
                            "nonce" => same(&ask("eth_getTransactionCount")?, want, who)?,
                            "code" => same(&ask("eth_getCode")?, want, who)?,
                            "storage" => {
                                for (slot, want) in want.as_object().expect("slots") {
                                    let asked = json!([who, slot, at]);
                                    let got = self.node.eth("eth_getStorageAt", asked)?;
                                    same(&got, want, slot)?;
                                }
                                None
                            }
                            other => return Err(format!("unknown field {other}")),
                        };
                    }
                }
                Ok(None)
            }
            "sendRawTransaction" => {
                same(&step["expect"], &json!(["accepted"]), "kind of answer")?;
                let (raw, hash) = self.transaction(&step["tx"]);
                let got = self.node.eth("eth_sendRawTransaction", json!([raw]))?;
                same(&got, &hash, "transaction")
            }
            "assertReceipt" => {
                let hash = self.transaction(&step["tx"]).1;
                let receipt = self.node.eth("eth_getTransactionReceipt", json!([hash]))?;
                let want = step
                    .get("block")
                    .map_or(Value::Null, |name| self.hash(name));
                same(&receipt["blockHash"], &want, "receipt")
            }
            "assertTxStatus" => {
                let hash = self.transaction(&step["tx"]).1;
                let tx = self.node.eth("eth_getTransactionByHash", json!([hash]))?;
                let status = match (&tx, &tx["blockHash"]) {
                    (Value::Null, _) => "dropped",
                    (_, Value::Null) => "pending",
                    _ => "included",
                };
                let expected = &step["expect"];
                if !expected
                    .as_array()
                    .expect("a list")
                    .contains(&json!(status))
                {
                    return Err(format!("{status}, expected {expected}"));
                }
                match step.get("includedIn") {
                    Some(name) => same(&tx["blockHash"], &self.hash(name), "included in"),
                    None => Ok(None),
                }
            }
            "assertLogs" => {
                let filter = json!({
                    "address": step["address"],
                    "fromBlock": step["fromBlock"],
                    "toBlock": step["toBlock"],
                });
                let logs = self.node.eth("eth_getLogs", json!([filter]))?;
                let got = logs.as_array().expect("logs").iter();
                let got: Vec<_> = got.map(|log| log["blockHash"].clone()).collect();
                let want = step["blocks"].as_array().expect("blocks").iter();
                let want: Vec<_> = want.map(|name| self.hash(name)).collect();
                same(&json!(got), &json!(want), "logs")
            }
            other => Err(format!("unknown step {other}")),
        }
    }
}
