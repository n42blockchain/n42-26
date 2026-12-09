#!/usr/bin/env bash
# CP1 next-block acceptance (n42-rs CP1 next-block amendment, draft 4) on
# gov5's shared vector v2: a CP1 init from the vector's bundle, which carries
# next-block.rlp, then a keyless follower start with no peers. Block P+1 must
# execute from the bundle and become the head, and its execution result must
# equal what header P+2 carries (`expected_p1_execution`: state root,
# receipts root, logs bloom, gas used, requests hash). A restart then removes
# the stored copy (if reth had not persisted P+1 yet) and still serves P+1.
#
# usage: scripts/cp1-next-block-e2e.sh <bin-dir> <run-dir> [cpus] [base-port]
#   <bin-dir>  holds n42-node and n42-init-snapshot (a release build)
#   <run-dir>  must not exist; it receives the bundle, the datadir and logs
# Ports used: base-port .. base-port+4 on 127.0.0.1 (default 42700).
set -euo pipefail
BIN=$1
RUN=$2
CPUS=${3:-0-3}
PORT=${4:-42700}
ROOT=$(cd "$(dirname "$0")/.." && pwd)
VECTOR=$ROOT/bin/n42-node/testdata/cp1_next_block_vector_v2.json
VECTOR_SHA=86692c45ef570fc781303d2f0063f2f7f2a8eb91f88deae96864ff28a61d33df

[ -e "$RUN" ] && { echo "REFUSE: $RUN exists"; exit 1; }
for p in $(seq "$PORT" $((PORT + 4))); do
  ss -ltnu | grep -q ":$p\b" && { echo "REFUSE: port $p busy"; exit 1; }
done
[ "$(sha256sum "$VECTOR" | cut -d' ' -f1)" = "$VECTOR_SHA" ] || { echo "FAIL: vector sha256"; exit 1; }
mkdir -p "$RUN/bundle" "$RUN/node"
echo "vector $VECTOR sha256 $VECTOR_SHA"
echo "binaries: $(sha256sum "$BIN/n42-node" | cut -c1-16) n42-node, $(sha256sum "$BIN/n42-init-snapshot" | cut -c1-16) n42-init-snapshot"

python3 -I - "$VECTOR" "$RUN" <<'PY'
import json, sys, pathlib
vector, run = json.load(open(sys.argv[1])), pathlib.Path(sys.argv[2])
for name, hexdata in vector["bundle_files_hex"].items():
    (run / "bundle" / name).write_bytes(bytes.fromhex(hexdata.removeprefix("0x")))
(run / "genesis.json").write_text(json.dumps(vector["genesis"], indent=1))
PY

echo "--- init"
taskset -c "$CPUS" "$BIN/n42-init-snapshot" --chain "$RUN/genesis.json" \
  --datadir "$RUN/node/reth" --n42-data-dir "$RUN/node/consensus" --bundle "$RUN/bundle" \
  2>&1 | tee "$RUN/init.log"
[ -f "$RUN/node/consensus/cp1-next-block.rlp" ] || { echo "FAIL: init stored no next block"; exit 1; }

echo "--- node (keyless follower, no peers)"
mkdir -m 700 -p "$RUN/keys"
(umask 077; head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > "$RUN/keys/p2p.hex"; echo >> "$RUN/keys/p2p.hex")
start_node() {
  env -i PATH="$PATH" HOME="$HOME" RUST_LOG=info,libp2p_mdns=off \
    N42_FOLLOWER_MODE=1 N42_P2P_KEY=@"$RUN/keys/p2p.hex" \
    N42_DATA_DIR="$RUN/node/consensus" N42_CONSENSUS_PORT=$PORT N42_STARHUB_PORT=$((PORT + 1)) \
    N42_LISTEN_IP=127.0.0.1 N42_ENABLE_MDNS=0 N42_ENABLE_DHT=0 N42_NO_AUTO_CONNECT=1 \
    setsid taskset -c "$CPUS" "$BIN/n42-node" node --chain "$RUN/genesis.json" --datadir "$RUN/node/reth" \
      --disable-discovery --addr 127.0.0.1 --port $((PORT + 2)) --max-inbound-peers 0 --max-outbound-peers 0 \
      --http --http.addr 127.0.0.1 --http.port $((PORT + 3)) --authrpc.addr 127.0.0.1 --authrpc.port $((PORT + 4)) \
      --ipcdisable --engine.persistence-threshold 0 --color never > "$RUN/node.log" 2>&1 < /dev/null &
  NODE=$!
}
start_node
echo "node pid $NODE"
stop() { kill -TERM "$NODE" 2>/dev/null || true; for _ in $(seq 1 100); do kill -0 "$NODE" 2>/dev/null || break; sleep 0.2; done; }
trap stop EXIT

RESULT=""
for _ in $(seq 1 300); do
  if grep -q "CP1 next block executed from the bundle" "$RUN/node.log"; then RESULT=imported; break; fi
  if grep -qE "CP1 next block (not imported|not used|from the bundle did not|has no header view)" "$RUN/node.log"; then RESULT=failed; break; fi
  kill -0 "$NODE" 2>/dev/null || { RESULT=exited; break; }
  sleep 0.2
done
grep -E "CP1 next block|authenticated Gov5 catch-up" "$RUN/node.log" | sed 's/^/node: /' || true
[ "$RESULT" = imported ] || { echo "FAIL: node result '${RESULT:-timeout}'"; exit 1; }
sleep 1

python3 -I - "$VECTOR" "$RUN" $((PORT + 3)) <<'PY'
import json, sys, pathlib, urllib.request
vector, run, port = json.load(open(sys.argv[1])), pathlib.Path(sys.argv[2]), int(sys.argv[3])
def rpc(method, *params):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": list(params)}).encode()
    req = urllib.request.Request(f"http://127.0.0.1:{port}", body, {"Content-Type": "application/json"})
    reply = json.load(urllib.request.urlopen(req, timeout=10))
    if "error" in reply:
        raise SystemExit(f"FAIL: {method}: {reply['error']}")
    return reply["result"]
fails = []
def check(what, got, want):
    ok = str(got).lower() == str(want).lower()
    print(f"{'ok  ' if ok else 'FAIL'} {what}: {got}" + ("" if ok else f" (want {want})"))
    ok or fails.append(what)
number = int(vector["pivot_number"]) + 1
block = rpc("eth_getBlockByNumber", hex(number), False)
check("block P+1 hash", block and block["hash"], vector["block_hash"])
check("block P+1 transactions", block and len(block["transactions"]), len(vector["txs"]))
check("block P+1 tx hashes", block and block["transactions"], [tx["hash"] for tx in vector["txs"]])
receipts = rpc("eth_getBlockReceipts", hex(number)) or []
check("receipts status", [r["status"] for r in receipts], ["0x1"] * len(vector["txs"]))
# The execution result header P+2 carries, as this node filed it.
want = vector["expected_p1_execution"]
log = (run / "node" / "consensus" / "executed_fields.log").read_bytes()
key = bytes.fromhex(vector["block_hash"].removeprefix("0x"))
at = log.rfind(key)
if at < 0:
    fails.append("executed fields filed")
    print("FAIL executed fields of P+1: not filed")
else:
    rec = log[at:at + 392]
    check("P+1 state root (QMDB)", "0x" + rec[32:64].hex(), want["state_root"])
    check("P+1 receipts root", "0x" + rec[64:96].hex(), want["receipts_root"])
    check("P+1 logs bloom", "0x" + rec[96:352].hex(), want["logs_bloom"])
    check("P+1 gas used", int.from_bytes(rec[352:360], "big"), want["gas_used"])
    check("P+1 requests hash", "0x" + rec[360:392].hex(), want["requests_hash"])
print("RESULT (first start)", "PASS" if not fails else f"FAIL ({', '.join(fails)})")
sys.exit(1 if fails else 0)
PY

# The stored copy is kept until reth persists P+1, then removed; a restart
# (head past P) removes it in any case and still serves P+1.
STORED=$RUN/node/consensus/cp1-next-block.rlp
echo "stored copy after the first start: $([ -e "$STORED" ] && echo kept || echo removed)"
grep -E "CP1 next block (persisted|copy kept)" "$RUN/node.log" | sed 's/^/node: /' || true
stop
echo "--- restart"
mv "$RUN/node.log" "$RUN/node-1.log"
start_node
echo "node pid $NODE"
for _ in $(seq 1 300); do
  grep -q "N42 consensus layer initialized" "$RUN/node.log" && break
  kill -0 "$NODE" 2>/dev/null || { echo "FAIL: node exited on restart"; exit 1; }
  sleep 0.2
done
sleep 2
grep -E "CP1 next block" "$RUN/node.log" | sed 's/^/node: /' || true
[ -e "$STORED" ] && { echo "FAIL: stored copy left after the restart"; exit 1; }
python3 -I - "$VECTOR" $((PORT + 3)) <<'PY'
import json, sys, urllib.request
vector, port = json.load(open(sys.argv[1])), int(sys.argv[2])
body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "eth_getBlockByNumber",
                   "params": [hex(int(vector["pivot_number"]) + 1), False]}).encode()
req = urllib.request.Request(f"http://127.0.0.1:{port}", body, {"Content-Type": "application/json"})
block = json.load(urllib.request.urlopen(req, timeout=10)).get("result")
ok = block is not None and block["hash"].lower() == vector["block_hash"].lower()
print(f"{'ok  ' if ok else 'FAIL'} block P+1 after the restart: {block and block['hash']}")
print("RESULT", "PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
PY
