//! A small Profile-1 chain and CP1 bundle for tests: an AM39 genesis whose
//! five validators have deterministic BLS keys, headers 1..=P+k sealed by
//! their leaders with a Commit QC of the parent embedded in each, a QMDB
//! state after P with live, dead and retained-empty slots written as
//! FMT_03_TOMBSTONE, the matching state dump, and the manifest.

use super::*;
use alloy_consensus::Header;
use alloy_eips::eip1559::BaseFeeParams;
use alloy_primitives::{Bytes, U256};
use n42_network::h2_v4::commit_signing_message;
use n42_network::h2_wire::encode_h2_qc;
use n42_primitives::BlsSecretKey;
use n42_primitives::bls::AggregateSignature;
use n42_twig_core::qmdb_compat::{QmdbCompatTree, QmdbOperation};
use n42_twig_core::{NULL_HASH, TWIG_SIZE, hash_leaf, hash_node};
use serde_json::{Value, json};
use std::path::PathBuf;

const VALIDATORS: usize = 5;

pub(crate) fn keys() -> Vec<BlsSecretKey> {
    (1..=VALIDATORS as u8)
        .map(|seed| BlsSecretKey::key_gen(&[seed; 32]).unwrap())
        .collect()
}

/// The AM39 test genesis with this fixture's validator keys and the
/// configDigest recomputed. `chain_id` replaces the file's.
pub(crate) fn genesis_text(chain_id: u64) -> String {
    genesis_text_in(chain_shape(chain_id))
}

pub(crate) fn genesis_text_in(shape: Shape) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/n42-chainspec/testdata/profile1/am39/genesis-mxa1-am39.json");
    let mut raw: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let keys = keys();
    let validators = raw["config"]["hotstuff"]["validators"]
        .as_array_mut()
        .unwrap();
    validators.truncate(VALIDATORS);
    assert_eq!(validators.len(), VALIDATORS);
    for (validator, key) in validators.iter_mut().zip(&keys) {
        validator["blsKey"] = json!(format!(
            "0x{}",
            alloy_primitives::hex::encode(key.public_key().to_bytes())
        ));
    }
    raw["config"]["chainId"] = json!(shape.chain_id);
    if shape.alloc_changes {
        let alloc = raw["alloc"].as_object_mut().unwrap();
        alloc.extend(alloc_json().as_object().unwrap().clone());
    }
    let (digest, _) =
        n42_chainspec::profile1::profile1_config_digest(raw["config"].as_object().unwrap())
            .unwrap();
    raw["extraData"] = json!(digest.to_string());
    serde_json::to_string_pretty(&raw).unwrap()
}

pub(crate) fn genesis(shape: Shape) -> Genesis {
    let (spec, _, _) =
        n42_chainspec::profile1::profile1_chain_spec_from_text(&genesis_text_in(shape)).unwrap();
    spec.genesis
}

fn bitmap(count: usize, signers: &[usize]) -> Vec<u8> {
    let mut bitmap = (count as u16).to_le_bytes().to_vec();
    bitmap.resize(2 + count.div_ceil(8), 0);
    for signer in signers {
        bitmap[2 + signer / 8] |= 1 << (signer % 8);
    }
    bitmap
}

/// A commit-domain QC (zero changes hash) by validators 0..4 of `keys`.
pub(crate) fn commit_qc(
    keys: &[BlsSecretKey],
    identity: H2V4ChainIdentity,
    view: u64,
    block_hash: B256,
) -> H2QuorumCertificate {
    let message = commit_signing_message(identity, view, block_hash, B256::ZERO);
    let signers = [0, 1, 2, 3];
    let signatures: Vec<_> = signers
        .iter()
        .map(|i| keys[*i].sign_h2_v4(&message))
        .collect();
    let refs: Vec<_> = signatures.iter().collect();
    H2QuorumCertificate {
        view,
        block_hash,
        aggregate_signature: AggregateSignature::aggregate(&refs)
            .unwrap()
            .to_bytes()
            .to_vec(),
        signers_bitmap: bitmap(keys.len(), &signers),
    }
}

/// The state after P, kept as accounts so the dump can be written from it.
#[derive(Clone, Debug, Default)]
pub(crate) struct State {
    pub accounts: BTreeMap<Address, GenesisAccount>,
    /// Accounts QMDB keeps as an empty leaf `[0]` (EIP-161) and reth drops.
    pub retained_empty: Vec<Address>,
}

/// What a fixture's chain and QMDB log look like.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Shape {
    pub chain_id: u64,
    /// The append position of the state after P. Slots up to it are filled by
    /// rewriting one storage slot, which is cleared at the end, so every live
    /// slot sits in the first twig. 0: only the state's own slots.
    pub next_slot: u64,
    /// One dead slot in the middle has a zero leaf hash, and the state root is
    /// the root of that log.
    pub zero_leaf: bool,
    /// The genesis allocates [`ALLOC_KEPT`] and [`ALLOC_GONE`] with storage.
    /// At P the first has other slot values and the second does not exist.
    pub alloc_changes: bool,
    /// Two more accounts at P have the same code.
    pub codes: bool,
}

/// Allocated with the slots 1..=5 of [`ALLOC_SLOTS`]. At P slots 1 to 3 are 7,
/// slot 4 is cleared and slot 5 is unchanged.
pub(crate) const ALLOC_KEPT: Address = Address::repeat_byte(0xa1);
/// Allocated with slot 1; does not exist at P.
pub(crate) const ALLOC_GONE: Address = Address::repeat_byte(0xa2);
/// Below 7, above 7, above 7 with a first byte below 7, cleared, unchanged.
pub(crate) const ALLOC_SLOTS: [u64; 5] = [5, 9, 0x100, 3, 6];

/// The two allocations of [`Shape::alloc_changes`] as genesis JSON.
pub(crate) fn alloc_json() -> Value {
    let slot = |value: u64| B256::from(U256::from(value)).to_string();
    let storage: serde_json::Map<_, _> = (1..)
        .zip(ALLOC_SLOTS)
        .map(|(key, value)| (slot(key), json!(slot(value))))
        .collect();
    json!({
        ALLOC_KEPT.to_string(): { "nonce": "0x1", "balance": "0xa", "storage": storage },
        ALLOC_GONE.to_string(): { "balance": "0x5", "storage": { slot(1): slot(1) } },
    })
}

/// [`ALLOC_KEPT`] at P.
pub(crate) fn alloc_kept_at_p() -> GenesisAccount {
    account(1, 11, None, &[(1, 7), (2, 7), (3, 7), (5, 6)])
}

impl Default for Shape {
    fn default() -> Self {
        Self {
            chain_id: 1144,
            next_slot: 0,
            zero_leaf: false,
            alloc_changes: false,
            codes: false,
        }
    }
}

/// The default shape under another chain id.
pub(crate) fn chain_shape(chain_id: u64) -> Shape {
    Shape {
        chain_id,
        ..Shape::default()
    }
}

/// A test chain and its bundle.
pub(crate) struct Fixture {
    pub dir: tempfile::TempDir,
    pub genesis: Genesis,
    pub chain: Cp1Chain,
    pub keys: Vec<BlsSecretKey>,
    /// Headers 0..=P+k (0 is genesis).
    pub headers: Vec<Profile1Header>,
    pub p: u64,
    pub k: u64,
    pub state: State,
    pub qmdb: Vec<u8>,
    pub anchor_qc: H2QuorumCertificate,
}

impl Fixture {
    /// Chain 1144 with pivot `p` and an anchor QC on block `p + k`.
    pub(crate) fn new(p: u64, k: u64) -> Self {
        Self::with_identity(p, k, None)
    }

    /// As [`Self::new`]; `qc_identity` signs the anchor QC under another
    /// identity.
    pub(crate) fn with_identity(p: u64, k: u64, qc_identity: Option<H2V4ChainIdentity>) -> Self {
        Self::build(p, k, qc_identity, false, &[], Shape::default())
    }

    /// As [`Self::new`], with an account touched to empty whose `[0]` leaf
    /// the QMDB state retains.
    pub(crate) fn with_retained_empty(p: u64, k: u64) -> Self {
        Self::build(p, k, None, true, &[], Shape::default())
    }

    /// Review (task 14): as [`Self::with_retained_empty`], plus further
    /// retained empty-account leaves `[0]`, each with the given storage.
    pub(crate) fn with_extra_empties(p: u64, k: u64, extra: &[(Address, Vec<(u8, u8)>)]) -> Self {
        Self::build(p, k, None, true, extra, Shape::default())
    }

    /// As [`Self::new`], in the given shape.
    pub(crate) fn with_shape(p: u64, k: u64, shape: Shape) -> Self {
        Self::build(p, k, None, false, &[], shape)
    }

    fn build(
        p: u64,
        k: u64,
        qc_identity: Option<H2V4ChainIdentity>,
        retain_empty: bool,
        extra: &[(Address, Vec<(u8, u8)>)],
        shape: Shape,
    ) -> Self {
        let genesis = genesis(shape);
        let chain = Cp1Chain::from_genesis(&genesis).unwrap();
        let keys = keys();
        let (tree, state) = build_state(&genesis, retain_empty, extra, shape);
        let zeroed = shape.zero_leaf.then(|| zero_one_leaf(&tree));
        let root = zeroed.map_or_else(|| B256::from(tree.root()), |(_, root)| root);
        let headers = build_headers(&chain, &keys, p, k, root);
        let anchor = &headers[(p + k) as usize];
        let anchor_qc = commit_qc(
            &keys,
            qc_identity.unwrap_or(chain.identity()),
            p + k,
            anchor.hash(),
        );
        let mut qmdb = encode_fmt03(
            &tree,
            chain.chain_id,
            chain.genesis_hash,
            p,
            headers[p as usize].hash(),
        );
        if let Some((leaf, root)) = zeroed {
            replace_leaf_and_root(&mut qmdb, leaf, root);
        }
        let fixture = Self {
            dir: tempfile::tempdir().unwrap(),
            genesis,
            chain,
            keys,
            headers,
            p,
            k,
            state,
            qmdb,
            anchor_qc,
        };
        fixture.write();
        fixture
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub(crate) fn root(&self) -> B256 {
        self.headers[(self.p + 1) as usize].header.state_root
    }

    pub(crate) fn lowest(&self) -> u64 {
        self.p.saturating_sub(CP1_ANCESTORS).max(1)
    }

    /// Writes every file and the manifest.
    pub(crate) fn write(&self) {
        let p = self.p as usize;
        std::fs::write(self.path(HEADER), self.headers[p].encode()).unwrap();
        std::fs::write(self.path(NEXT_HEADER), self.headers[p + 1].encode()).unwrap();
        std::fs::write(self.path(QMDB), &self.qmdb).unwrap();
        self.write_dump(&self.state);
        let top = self.anchor_qc_block();
        let raws: Vec<Vec<u8>> = (self.lowest()..=top)
            .rev()
            .map(|n| self.headers[n as usize].encode())
            .collect();
        std::fs::write(self.path(COMMIT_QC), encode_payload(&self.anchor_qc, &raws)).unwrap();
        self.write_manifest(|_| {});
    }

    fn anchor_qc_block(&self) -> u64 {
        self.headers
            .iter()
            .position(|h| h.hash() == self.anchor_qc.block_hash)
            .map_or(self.p + self.k, |n| n as u64)
    }

    pub(crate) fn write_dump(&self, state: &State) {
        let mut out = format!("{}\n", json!({ "root": self.root() }));
        for (address, account) in &state.accounts {
            let mut row = serde_json::to_value(account).unwrap();
            row["address"] = json!(address);
            out.push_str(&row.to_string());
            out.push('\n');
        }
        std::fs::write(self.path(STATE), out).unwrap();
    }

    pub(crate) fn manifest(&self) -> Manifest {
        let mut files = BTreeMap::new();
        for name in DATA_FILES {
            files.insert(name.to_owned(), sha256_file(&self.path(name)).unwrap());
        }
        Manifest {
            format: FORMAT.to_owned(),
            chain_id: self.chain.chain_id,
            genesis_hash: self.chain.genesis_hash,
            pivot_number: self.p,
            pivot_hash: self.headers[self.p as usize].hash(),
            post_state_root: self.root(),
            deferred_depth: 1,
            anchor_qc_view: self.anchor_qc.view,
            anchor_block_number: self.anchor_qc_block(),
            anchor_block_hash: self.anchor_qc.block_hash,
            anchor_lowest_header: self.lowest(),
            files_sha256: files,
            extra: BTreeMap::from([(
                "qmdb_next_slot".to_owned(),
                json!(fmt03_next_slot(&self.qmdb)),
            )]),
        }
    }

    /// Rewrites the manifest from the files as they are, after `edit`.
    pub(crate) fn write_manifest(&self, edit: impl FnOnce(&mut Manifest)) {
        let mut manifest = self.manifest();
        edit(&mut manifest);
        std::fs::write(
            self.path(MANIFEST),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
    }

    pub(crate) fn verify(&self) -> eyre::Result<VerifiedBundle> {
        verify_bundle(self.dir.path(), &self.chain)
    }

    /// Block `number` on the wire, `rlp([header, txs, verifiers, rewards,
    /// ...])`, with `body` the RLP items after the header. The fixture's
    /// headers commit to an empty body: `next_block_body()`.
    pub(crate) fn block_rlp(&self, number: u64, body: &[Vec<u8>]) -> Vec<u8> {
        let header = self.headers[number as usize].encode();
        let payload_length = header.len() + body.iter().map(Vec::len).sum::<usize>();
        let mut out = Vec::new();
        alloy_rlp::Header {
            list: true,
            payload_length,
        }
        .encode(&mut out);
        out.extend_from_slice(&header);
        for item in body {
            out.extend_from_slice(item);
        }
        out
    }

    /// The body every fixture header commits to: no transactions, no
    /// verifiers, no rewards.
    pub(crate) fn next_block_body() -> Vec<Vec<u8>> {
        vec![vec![0xc0], vec![0xc0], vec![0xc0]]
    }

    /// Writes the parts that only `/2` has and its manifest, after `edit`.
    pub(crate) fn write_format_2(&self, edit: impl FnOnce(&mut Manifest)) {
        for (name, number) in [(BLOCK, self.p), (NEXT_BLOCK, self.p + 1)] {
            let raw = self.block_rlp(number, &Self::next_block_body());
            std::fs::write(self.path(name), raw).unwrap();
        }
        std::fs::write(self.path(CODES), encode_codes(&self.codes())).unwrap();
        self.write_manifest_2(edit);
    }

    /// The codes of the state by hash.
    pub(crate) fn codes(&self) -> BTreeMap<B256, Bytes> {
        self.state
            .accounts
            .values()
            .filter_map(|account| account.code.clone())
            .filter(|code| !code.is_empty())
            .map(|code| (keccak256(&code), code))
            .collect()
    }

    /// The `/2` manifest of the files as they are, after `edit`.
    pub(crate) fn write_manifest_2(&self, edit: impl FnOnce(&mut Manifest)) {
        let slots = |account: &GenesisAccount| account.storage.as_ref().map_or(0, BTreeMap::len);
        let accounts = self.state.accounts.len();
        let slots: usize = self.state.accounts.values().map(slots).sum();
        self.write_manifest(|manifest| {
            manifest.format = FORMAT_2.to_owned();
            for name in FORMAT_2_FILES {
                let sha256 = sha256_file(&self.path(name)).unwrap();
                manifest.files_sha256.insert(name.to_owned(), sha256);
            }
            for (name, value) in [
                (NEXT_STATE_ROOT, json!(B256::repeat_byte(0x5a))),
                ("root_label", json!("the state after the pivot")),
                ("anchor_domain", json!("commit")),
                ("accounts", json!(accounts)),
                ("storage_slots", json!(slots)),
                ("qmdb_live_leaves", json!(accounts + slots)),
                (EMPTY_COUNTS_COMPLETE, json!(true)),
                ("empty_accounts", json!(0)),
                ("empty_accounts_with_storage", json!(0)),
                ("retained_empty", json!(0)),
            ] {
                manifest.extra.insert(name.to_owned(), value);
            }
            edit(manifest);
        });
    }

    /// Writes `raw` as `next-block.rlp` and lists it in the manifest.
    pub(crate) fn write_next_block(&self, raw: &[u8]) {
        std::fs::write(self.path(NEXT_BLOCK), raw).unwrap();
        let sha = sha256_file(&self.path(NEXT_BLOCK)).unwrap();
        self.write_manifest(|manifest| {
            manifest.files_sha256.insert(NEXT_BLOCK.to_owned(), sha);
        });
    }
}

/// `codes.bin` with `codes` in the order given.
pub(crate) fn encode_codes<'a>(codes: impl IntoIterator<Item = (&'a B256, &'a Bytes)>) -> Vec<u8> {
    let mut out = Vec::new();
    for (_, code) in codes {
        out.extend_from_slice(&(code.len() as u32).to_le_bytes());
        out.extend_from_slice(code);
    }
    out
}

fn encode_payload(qc: &H2QuorumCertificate, headers: &[Vec<u8>]) -> Vec<u8> {
    let qc = encode_h2_qc(qc).unwrap();
    let mut out = (qc.len() as u32).to_le_bytes().to_vec();
    out.extend_from_slice(&qc);
    out.extend_from_slice(&(headers.len() as u16).to_le_bytes());
    for header in headers {
        out.extend_from_slice(&(header.len() as u32).to_le_bytes());
        out.extend_from_slice(header);
    }
    out
}

/// Rewrites `commit-qc.bin` with `qc` and the headers from its block down to
/// `lowest`.
pub(crate) fn write_payload(fixture: &Fixture, qc: &H2QuorumCertificate, top: u64, lowest: u64) {
    write_payload_of(fixture, qc, (lowest..=top).rev());
}

/// Rewrites `commit-qc.bin` with `qc` and the headers of `numbers`.
pub(crate) fn write_payload_of(
    fixture: &Fixture,
    qc: &H2QuorumCertificate,
    numbers: impl Iterator<Item = u64>,
) {
    let raws: Vec<Vec<u8>> = numbers
        .map(|n| fixture.headers[n as usize].encode())
        .collect();
    std::fs::write(fixture.path(COMMIT_QC), encode_payload(qc, &raws)).unwrap();
}

pub(crate) fn account(
    nonce: u64,
    balance: u64,
    code: Option<&[u8]>,
    storage: &[(u8, u8)],
) -> GenesisAccount {
    GenesisAccount {
        nonce: (nonce != 0).then_some(nonce),
        balance: U256::from(balance),
        code: code.map(Bytes::copy_from_slice),
        storage: (!storage.is_empty()).then(|| {
            storage
                .iter()
                .map(|(slot, value)| (B256::with_last_byte(*slot), B256::with_last_byte(*value)))
                .collect()
        }),
        private_key: None,
    }
}

fn account_op(address: &Address, account: Option<&GenesisAccount>) -> QmdbOperation {
    QmdbOperation {
        key: gov5_account_key(&address.0.0),
        value: account.map(|account| {
            let code_hash = account
                .code
                .as_ref()
                .map_or(alloy_primitives::KECCAK256_EMPTY, keccak256);
            encode_gov5_account_value(
                account.nonce.unwrap_or_default(),
                &account.balance.to_be_bytes::<32>(),
                &code_hash.0,
            )
        }),
    }
}

fn slot_op(address: &Address, slot: u8, value: Option<u8>) -> QmdbOperation {
    QmdbOperation {
        key: gov5_storage_key(&address.0.0, &B256::with_last_byte(slot).0),
        value: value.map(|value| B256::with_last_byte(value).to_vec()),
    }
}

/// The genesis state, then two blocks of changes: a new contract with
/// storage, a balance change (a dead slot), a slot written and then cleared
/// (a dead slot and no key), and an account emptied: deleted, or with
/// `retain_empty` touched to empty and kept as a `[0]` leaf.
fn build_state(
    genesis: &Genesis,
    retain_empty: bool,
    extra: &[(Address, Vec<(u8, u8)>)],
    shape: Shape,
) -> (QmdbCompatTree, State) {
    let mut tree = n42_chainspec::profile1::qmdb_genesis_tree(genesis).unwrap();
    let mut state = State::default();
    for (address, account) in &genesis.alloc {
        let empty = account.nonce.unwrap_or_default() == 0
            && account.balance.is_zero()
            && account.code.as_ref().is_none_or(|code| code.is_empty());
        if !empty {
            state.accounts.insert(*address, account.clone());
        }
    }
    let contract = Address::repeat_byte(0xc1);
    let changed = *state
        .accounts
        .iter()
        .find(|(_, account)| account.code.is_none())
        .unwrap()
        .0;
    let emptied = Address::repeat_byte(0xe0);

    let new_contract = account(
        1,
        0,
        Some(&[0x60, 0x00, 0x60, 0x00, 0xf3]),
        &[(1, 7), (2, 9)],
    );
    let mut changed_account = state.accounts[&changed].clone();
    changed_account.balance += U256::from(12345);
    changed_account.nonce = Some(changed_account.nonce.unwrap_or_default() + 1);
    tree.apply_sorted_ops([
        account_op(&contract, Some(&new_contract)),
        slot_op(&contract, 1, Some(7)),
        slot_op(&contract, 2, Some(9)),
        slot_op(&contract, 3, Some(4)),
        account_op(&changed, Some(&changed_account)),
        account_op(&emptied, Some(&account(1, 5, None, &[]))),
    ])
    .unwrap();
    let mut value = 4;
    while tree.next_slot() < shape.next_slot {
        value = if value == 4 { 5 } else { 4 };
        tree.apply_sorted_ops([slot_op(&contract, 3, Some(value))])
            .unwrap();
    }
    let mut ops = vec![
        slot_op(&contract, 3, None),
        account_op(
            &emptied,
            retain_empty.then(|| account(0, 0, None, &[])).as_ref(),
        ),
    ];
    for (address, storage) in extra {
        ops.push(account_op(address, Some(&account(0, 0, None, &[]))));
        for (slot, value) in storage {
            ops.push(slot_op(address, *slot, Some(*value)));
        }
    }
    if shape.codes {
        for byte in [0xc2, 0xc3] {
            let address = Address::repeat_byte(byte);
            let same = account(1, 0, Some(&[0x5f, 0x5f, 0xf3]), &[]);
            ops.push(account_op(&address, Some(&same)));
            state.accounts.insert(address, same);
        }
    }
    if shape.alloc_changes {
        let kept = alloc_kept_at_p();
        ops.extend([
            account_op(&ALLOC_KEPT, Some(&kept)),
            slot_op(&ALLOC_KEPT, 1, Some(7)),
            slot_op(&ALLOC_KEPT, 2, Some(7)),
            slot_op(&ALLOC_KEPT, 3, Some(7)),
            slot_op(&ALLOC_KEPT, 4, None),
            slot_op(&ALLOC_GONE, 1, None),
            account_op(&ALLOC_GONE, None),
        ]);
        state.accounts.insert(ALLOC_KEPT, kept);
        state.accounts.remove(&ALLOC_GONE);
    }
    tree.apply_sorted_ops(ops).unwrap();
    state.accounts.insert(contract, new_contract);
    state.accounts.insert(changed, changed_account);
    if retain_empty {
        state.retained_empty.push(emptied);
    }
    state
        .retained_empty
        .extend(extra.iter().map(|(address, _)| *address));
    (tree, state)
}

/// The first dead slot's leaf hash, and the state root when that leaf is zero.
fn zero_one_leaf(tree: &QmdbCompatTree) -> (B256, B256) {
    let slot = tree
        .snapshot()
        .entries
        .iter()
        .position(|entry| !entry.active)
        .unwrap();
    let mut form = tree.leaf_form();
    let twig = &mut form.twigs[slot / TWIG_SIZE];
    let leaves = twig.leaves.as_mut().unwrap();
    let leaf = std::mem::replace(&mut leaves[slot % TWIG_SIZE], NULL_HASH);
    let mut level = leaves.clone();
    level.resize(TWIG_SIZE, NULL_HASH);
    while level.len() > 1 {
        level = level
            .chunks(2)
            .map(|pair| hash_node(&pair[0], &pair[1]))
            .collect();
    }
    twig.leaf_root = level[0];
    let root = QmdbCompatTree::from_leaf_form(&form).unwrap().root();
    (B256::from(leaf), B256::from(root))
}

/// Offsets in an FMT_03 header.
const FMT03_ROOT_AT: usize = 8 + 8 + 32 + 8 + 32;
const FMT03_NEXT_SLOT_AT: usize = FMT03_ROOT_AT + 32;

fn fmt03_next_slot(qmdb: &[u8]) -> u64 {
    let field = &qmdb[FMT03_NEXT_SLOT_AT..FMT03_NEXT_SLOT_AT + 8];
    u64::from_le_bytes(field.try_into().unwrap())
}

/// Zeroes the leaf hash `leaf` in an FMT_03 stream, writes `root` into its
/// header and renews the digest.
fn replace_leaf_and_root(qmdb: &mut [u8], leaf: B256, root: B256) {
    let at = qmdb
        .windows(32)
        .position(|window| window == leaf.as_slice())
        .unwrap();
    qmdb[at..at + 32].fill(0);
    qmdb[FMT03_ROOT_AT..FMT03_ROOT_AT + 32].copy_from_slice(root.as_slice());
    let end = qmdb.len() - 32;
    let digest = blake3::hash(&qmdb[..end]);
    qmdb[end..].copy_from_slice(digest.as_bytes());
}

/// The positional tree as FMT_03: live slots as kind 1, a full twig without a
/// live slot as one kind-3 record, other dead slots as kind-2 tombstones.
pub(crate) fn encode_fmt03(
    tree: &QmdbCompatTree,
    chain_id: u64,
    genesis_hash: B256,
    block_number: u64,
    block_hash: B256,
) -> Vec<u8> {
    let snapshot = tree.snapshot();
    let form = tree.leaf_form();
    let dead_twig = |slot: usize| {
        let twig = &snapshot.entries[slot / TWIG_SIZE * TWIG_SIZE..];
        twig.len() >= TWIG_SIZE && twig[..TWIG_SIZE].iter().all(|entry| !entry.active)
    };
    let tombstones = snapshot
        .entries
        .iter()
        .enumerate()
        .filter(|(slot, entry)| {
            !entry.active && (slot.is_multiple_of(TWIG_SIZE) || !dead_twig(*slot))
        })
        .count() as u64;
    let mut out = FMT03_MAGIC.to_vec();
    out.extend_from_slice(&chain_id.to_le_bytes());
    out.extend_from_slice(genesis_hash.as_slice());
    out.extend_from_slice(&block_number.to_le_bytes());
    out.extend_from_slice(block_hash.as_slice());
    out.extend_from_slice(&tree.root());
    out.extend_from_slice(&snapshot.next_slot.to_le_bytes());
    out.extend_from_slice(&(snapshot.entries.len() as u64).to_le_bytes());
    out.extend_from_slice(&tombstones.to_le_bytes());
    for (slot, entry) in snapshot.entries.iter().enumerate() {
        if dead_twig(slot) {
            if slot.is_multiple_of(TWIG_SIZE) {
                out.extend_from_slice(&(slot as u64).to_le_bytes());
                out.push(3);
                out.extend_from_slice(&(TWIG_SIZE as u16).to_le_bytes());
                out.extend_from_slice(&form.twigs[slot / TWIG_SIZE].leaf_root);
            }
            continue;
        }
        out.extend_from_slice(&(slot as u64).to_le_bytes());
        if entry.active {
            out.push(1);
            out.extend_from_slice(&entry.key);
            out.extend_from_slice(&(entry.value.len() as u32).to_le_bytes());
            out.extend_from_slice(&entry.value);
        } else {
            out.push(2);
            out.extend_from_slice(&hash_leaf(&entry.key, &entry.value));
        }
    }
    let digest = blake3::hash(&out);
    out.extend_from_slice(digest.as_bytes());
    out
}

/// Headers 0..=p+k: view = number, sealed by the view's leader, each
/// embedding the Commit QC of its parent; header p+1 carries `root`.
fn build_headers(
    chain: &Cp1Chain,
    keys: &[BlsSecretKey],
    p: u64,
    k: u64,
    root: B256,
) -> Vec<Profile1Header> {
    let mut headers = vec![chain.genesis_header.clone()];
    let interval = chain.config.block_interval_ms / 1000;
    for number in 1..=p + k {
        let parent = headers.last().unwrap().clone();
        let view = number;
        let leader = n42_consensus::leader_index(
            view,
            u64::from(chain.validators.len()),
            chain.schedule.tenure,
        ) as usize;
        let qc = if number >= 2 {
            encode_h2_qc(&commit_qc(keys, chain.identity(), view - 1, parent.hash())).unwrap()
        } else {
            Vec::new()
        };
        let mut header = Profile1Header {
            header: Header {
                parent_hash: parent.hash(),
                ommers_hash: B256::ZERO,
                beneficiary: chain.config.validators[leader].address,
                state_root: if number == p + 1 {
                    root
                } else {
                    B256::with_last_byte(number as u8)
                },
                transactions_root: alloy_consensus::EMPTY_ROOT_HASH,
                receipts_root: alloy_consensus::EMPTY_ROOT_HASH,
                number,
                gas_limit: chain.config.gas_limit,
                gas_used: 0,
                timestamp: parent.header.timestamp + interval,
                extra_data: n42_chainspec::profile1::profile1_extra(view, &qc),
                base_fee_per_gas: parent.header.next_block_base_fee(BaseFeeParams::ethereum()),
                // gov5's rewards root of an empty reward list, so that
                // the empty body binds (`Fixture::next_block_body`).
                withdrawals_root: Some(n42_consensus::gov5_native_rewards_root(&[])),
                blob_gas_used: Some(0),
                excess_blob_gas: Some(0),
                parent_beacon_block_root: Some(B256::ZERO),
                requests_hash: Some(n42_chainspec::profile1::PROFILE1_REQUESTS_HASH),
                slot_number: Some(number),
                ..Default::default()
            },
            mobile_registry_root: B256::ZERO,
        };
        header.seal(&keys[leader]).unwrap();
        headers.push(header);
    }
    headers
}

/// Account `n` of a large state and its slot, if it has one. Addresses ascend
/// with `n`.
fn large_account(n: u64, slot_every: u64) -> (Address, GenesisAccount) {
    let mut address = [0x5a; 20];
    address[..8].copy_from_slice(&((n + 1) << 32).to_be_bytes());
    let slot = (n.is_multiple_of(slot_every)).then_some((1, 1 + (n % 200) as u8));
    let balance = 1_000_000_000_000_000 + n;
    let account = account(1 + n % 50, balance, None, slot.as_slice());
    (Address::from(address), account)
}

/// Writes a `/2` bundle of `accounts` accounts, every `slot_every`th with one
/// slot, and its `genesis.json` into the new directory `dir`. One twig is in
/// memory at a time.
pub(crate) fn write_large_bundle(dir: &Path, accounts: u64, slot_every: u64) {
    use std::io::{BufWriter, Seek, SeekFrom, Write};

    let shape = chain_shape(4405);
    let genesis = genesis(shape);
    let chain = Cp1Chain::from_genesis(&genesis).unwrap();
    let keys = keys();
    std::fs::create_dir(dir).unwrap();
    std::fs::write(dir.join("genesis.json"), genesis_text_in(shape)).unwrap();

    let create = |name: &str| {
        BufWriter::with_capacity(1 << 20, std::fs::File::create(dir.join(name)).unwrap())
    };
    let mut out = create(QMDB);
    out.write_all(&[0; 144]).unwrap();
    let mut twig_roots = Vec::new();
    let mut next_slot = 0u64;
    let mut ops = Vec::with_capacity(TWIG_SIZE);
    let mut close_twig = |ops: &mut Vec<QmdbOperation>| {
        let mut twig = QmdbCompatTree::new();
        twig.apply_sorted_ops(ops.drain(..)).unwrap();
        twig_roots.push(twig.root());
        for entry in twig.snapshot().entries {
            out.write_all(&next_slot.to_le_bytes()).unwrap();
            out.write_all(&[1]).unwrap();
            out.write_all(&entry.key).unwrap();
            out.write_all(&(entry.value.len() as u32).to_le_bytes())
                .unwrap();
            out.write_all(&entry.value).unwrap();
            next_slot += 1;
        }
    };
    let mut slots = 0u64;
    for n in 0..accounts {
        let (address, account) = large_account(n, slot_every);
        let mut new = vec![account_op(&address, Some(&account))];
        for (slot, value) in account.storage.iter().flatten() {
            slots += 1;
            new.push(slot_op(&address, slot[31], Some(value[31])));
        }
        for op in new {
            ops.push(op);
            if ops.len() == TWIG_SIZE {
                close_twig(&mut ops);
            }
        }
    }
    if !ops.is_empty() {
        close_twig(&mut ops);
    }
    out.flush().unwrap();
    drop(out);

    twig_roots.resize(twig_roots.len().next_power_of_two(), NULL_HASH);
    while twig_roots.len() > 1 {
        twig_roots = twig_roots
            .chunks(2)
            .map(|pair| hash_node(&pair[0], &pair[1]))
            .collect();
    }
    let root = B256::from(twig_roots[0]);

    let headers = build_headers(&chain, &keys, 3, 1, root);
    let mut head = FMT03_MAGIC.to_vec();
    head.extend_from_slice(&chain.chain_id.to_le_bytes());
    head.extend_from_slice(chain.genesis_hash.as_slice());
    head.extend_from_slice(&3u64.to_le_bytes());
    head.extend_from_slice(headers[3].hash().as_slice());
    head.extend_from_slice(root.as_slice());
    head.extend_from_slice(&next_slot.to_le_bytes());
    head.extend_from_slice(&next_slot.to_le_bytes());
    head.extend_from_slice(&0u64.to_le_bytes());
    assert_eq!(head.len(), 144);

    let anchor_qc = commit_qc(&keys, chain.identity(), 4, headers[4].hash());
    let small = Fixture {
        dir: tempfile::tempdir().unwrap(),
        genesis,
        chain,
        keys,
        headers,
        p: 3,
        k: 1,
        state: State::default(),
        qmdb: head.clone(),
        anchor_qc,
    };
    small.write();
    small.write_format_2(|_| {});
    for name in [HEADER, NEXT_HEADER, COMMIT_QC, BLOCK, NEXT_BLOCK, CODES] {
        std::fs::copy(small.path(name), dir.join(name)).unwrap();
    }

    let mut file = std::fs::File::options()
        .read(true)
        .write(true)
        .open(dir.join(QMDB))
        .unwrap();
    file.write_all(&head).unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    let mut digest = blake3::Hasher::new();
    let mut buffer = vec![0; 1 << 20];
    loop {
        let read = file.read(&mut buffer).unwrap();
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    file.write_all(digest.finalize().as_bytes()).unwrap();

    let mut out = create(STATE);
    writeln!(out, "{}", json!({ "root": root })).unwrap();
    for n in 0..accounts {
        let (address, account) = large_account(n, slot_every);
        let mut row = serde_json::to_value(account).unwrap();
        row["address"] = json!(address);
        writeln!(out, "{row}").unwrap();
    }
    out.flush().unwrap();

    small.write_manifest_2(|manifest| {
        for name in FORMAT_2_FILES {
            let sha256 = sha256_file(&dir.join(name)).unwrap();
            manifest.files_sha256.insert(name.to_owned(), sha256);
        }
        for (name, value) in [
            ("accounts", accounts),
            ("storage_slots", slots),
            ("qmdb_live_leaves", next_slot),
            ("qmdb_next_slot", next_slot),
        ] {
            manifest.extra.insert(name.to_owned(), json!(value));
        }
    });
    std::fs::copy(small.path(MANIFEST), dir.join(MANIFEST)).unwrap();
}
