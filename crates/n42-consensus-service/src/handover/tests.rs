use super::format::{
    BlockEntry, ChainPart, CommitEntry, FILE_NAME, FORMAT, LockBlock, LockEntry, MAX_BLOCKS,
    RecordHash, SignedParts, VERSION, checksum, decode, encode, encode_qc,
};
use super::*;
use alloy_primitives::{Address, Bytes};
use n42_chainspec::ValidatorInfo;
use n42_chainspec::profile1::Profile1Header;
use n42_consensus::protocol::quorum::VoteCollector;
use n42_primitives::BlsSecretKey;
use n42_primitives::consensus::H2V4ChainIdentity;
use serde_json::{Value, json};

/// What the error has to name, and the change that brings it.
type Broken = (&'static str, fn(&mut HandoverFile));

const GENESIS: B256 = B256::repeat_byte(0x48);

fn keys() -> Vec<BlsSecretKey> {
    (0..4u8)
        .map(|index| BlsSecretKey::key_gen(&[0x70 + index; 32]).unwrap())
        .collect()
}

pub(super) fn member() -> Member {
    let infos: Vec<_> = (keys().iter().enumerate())
        .map(|(index, key)| ValidatorInfo {
            address: Address::with_last_byte(index as u8),
            bls_public_key: key.public_key(),
            p2p_peer_id: None,
        })
        .collect();
    Member {
        chain_id: 4458,
        genesis_hash: GENESIS,
        signing: ConsensusSigningProfile::H2V4(H2V4ChainIdentity {
            chain_id: 4458,
            genesis_hash: GENESIS,
        }),
        validators: ValidatorSet::new(&infos, 1),
        index: 2,
        schedule: LeaderSchedule {
            tenure: 8,
            rotate_on_timeout_from: Some(0),
        },
        epoch_length: 200,
        profile1: true,
    }
}

pub(super) fn qc(view: u64, block: B256, domain: Domain) -> QuorumCertificate {
    let Member {
        signing,
        validators,
        ..
    } = member();
    let message = match domain {
        Domain::Prepare => signing.vote_message(view, block),
        Domain::Commit => signing.commit_message(view, block, B256::ZERO),
    };
    let mut votes = VoteCollector::new(view, block, 4);
    for (index, key) in keys().iter().enumerate().take(3) {
        votes
            .add_vote(index as u32, signing.sign(key, &message))
            .unwrap();
    }
    votes
        .build_qc_with_profile_message(&validators, &message, signing)
        .unwrap()
}

/// The hash of a block and its RLP.
fn block(number: u64, parent: B256, view: u64) -> (B256, Vec<u8>) {
    block_with(number, parent, view, |_| ())
}

pub(super) fn block_with(
    number: u64,
    parent: B256,
    view: u64,
    change: impl FnOnce(&mut Profile1Header),
) -> (B256, Vec<u8>) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../n42-chainspec/testdata/profile1/V1/header_profile_v1.json");
    let v1: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let raw = hex::decode(v1["headers"][0]["rlp"].as_str().unwrap().replace("0x", "")).unwrap();
    let mut header = Profile1Header::decode(&raw).unwrap();
    header.header.number = number;
    header.header.parent_hash = parent;
    header.header.withdrawals_root = Some(n42_consensus::gov5_native_rewards_root(&[]));
    header.header.extra_data = n42_network::gov5_header_extra(view, &[]).into();
    change(&mut header);
    let rlp = n42_network::encode_profile1_block_rlp(&header, &[], &[]);
    (header.hash(), rlp)
}

/// A commit at height 10 in view 547, blocks 11 and 12 above it, the lock of view 563 on
/// the last one, signed up to view 565.
struct Case {
    dir: tempfile::TempDir,
    file: HandoverFile,
}

impl Case {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let committed = B256::repeat_byte(0xc0);
        let (middle, middle_rlp) = block(11, committed, 560);
        let (top, top_rlp) = block(12, middle, 563);
        let member = member();
        let mut file = HandoverFile {
            format: FORMAT.to_owned(),
            version: VERSION,
            chain_id: member.chain_id,
            genesis_hash: GENESIS,
            epoch: 2,
            validator_set_hash: member.validator_set_hash(),
            member_index: member.index,
            public_key: member.public_key().unwrap().to_vec().into(),
            signed_up_to: 565,
            signed_parts: SignedParts {
                vote: Some(563),
                timeout: Some(565),
                ..Default::default()
            },
            records: vec![
                RecordHash {
                    name: "vote_log.bin".to_owned(),
                    len: Some(3),
                    sha256: Some(sha256(b"abc")),
                },
                RecordHash {
                    name: "not-there".to_owned(),
                    len: None,
                    sha256: None,
                },
            ],
            lock: lock(563, top, Domain::Prepare),
            commit: Some(CommitEntry {
                hash: committed,
                height: Some(10),
                view: 547,
                qc: encode_qc(&qc(547, committed, Domain::Commit)).unwrap(),
            }),
            lock_block: LockBlock::InFile,
            chain: ChainPart::Whole,
            blocks: Vec::new(),
            created_at: 1_766_500_000,
            client: "n42-26".to_owned(),
            tool_version: "1".to_owned(),
            checksum: B256::ZERO,
        };
        put(&dir, &mut file, 11, middle, &middle_rlp);
        put(&dir, &mut file, 12, top, &top_rlp);
        Self { dir, file }
    }

    /// Writes the file after `change` and checks it for the member.
    fn check(
        mut self,
        change: impl FnOnce(&Self, &mut HandoverFile),
    ) -> Result<Verified, HandoverError> {
        let mut file = self.file.clone();
        change(&self, &mut file);
        self.file = file;
        let raw = encode(&mut self.file)?;
        std::fs::write(self.dir.path().join(FILE_NAME), raw).unwrap();
        Handover::read(self.dir.path())?.verify(&member())
    }

    fn block_path(&self, at: usize) -> PathBuf {
        self.dir.path().join(self.file.blocks[at].file_name())
    }
}

fn lock(view: u64, block: B256, domain: Domain) -> LockEntry {
    LockEntry {
        domain,
        view,
        qc: encode_qc(&qc(view, block, domain)).unwrap(),
    }
}

fn put(dir: &tempfile::TempDir, file: &mut HandoverFile, number: u64, hash: B256, rlp: &[u8]) {
    let (entry, raw) = BlockEntry::of(number, hash, rlp, GENESIS).unwrap();
    std::fs::write(dir.path().join(entry.file_name()), raw).unwrap();
    file.blocks.push(entry);
}

/// The error of a file that is refused, as text.
fn refused(change: impl FnOnce(&Case, &mut HandoverFile)) -> String {
    Case::new().check(change).expect_err("refused").to_string()
}

#[test]
fn a_file_round_trips() {
    let verified = Case::new().check(|_, _| ()).unwrap();
    assert_eq!((verified.signed_up_to, verified.lock.view), (565, 563));
    assert_eq!(verified.domain, Domain::Prepare);
    assert_eq!(verified.commit.unwrap().height, Some(10));
    assert_eq!(verified.blocks.len(), 2);
}

/// The hash of the set is fixed by the format text, written out once more here.
#[test]
fn the_set_hash_is_the_one_of_the_format() {
    let mut bytes = b"n42-validator-set-v1".to_vec();
    bytes.extend(4458u64.to_be_bytes());
    bytes.extend(GENESIS);
    bytes.extend([0, 0, 0, 4]);
    for key in keys() {
        bytes.extend(key.public_key().to_bytes());
    }
    assert_eq!(member().validator_set_hash(), sha256(&bytes));
}

#[test]
fn the_other_places_of_the_locks_block() {
    // The block of the commit, locked again in a later view.
    let committed = B256::repeat_byte(0xc0);
    for (view, domain) in [(547, Domain::Commit), (570, Domain::Prepare)] {
        let verified = Case::new().check(|_, file| {
            file.lock = lock(view, committed, domain);
            file.lock_block = LockBlock::Committed;
            file.blocks.clear();
        });
        assert_eq!(verified.unwrap().lock.view, view);
    }
    let verified = Case::new().check(|_, file| {
        file.lock_block = LockBlock::Missing;
        file.chain = ChainPart::Part;
        file.blocks.clear();
    });
    assert_eq!(verified.unwrap().lock_block, LockBlock::Missing);
    // The upper part of the chain only.
    let verified = Case::new().check(|_, file| {
        file.chain = ChainPart::Part;
        file.blocks.remove(0);
    });
    assert_eq!(verified.unwrap().blocks.len(), 1);
    // Nothing committed: the blocks begin above genesis.
    let case = Case::new();
    let (first, rlp) = block(1, GENESIS, 3);
    let verified = case.check(|case, file| {
        file.commit = None;
        file.blocks.clear();
        put(&case.dir, file, 1, first, &rlp);
        file.lock = lock(4, first, Domain::Prepare);
        file.epoch = 0;
    });
    assert!(verified.unwrap().commit.is_none());
}

#[test]
fn a_file_for_another_member_is_refused() {
    let cases: [Broken; 6] = [
        ("the chain id", |file| file.chain_id += 1),
        ("the genesis hash", |file| file.genesis_hash = B256::ZERO),
        ("the validator set", |file| {
            file.validator_set_hash = B256::ZERO
        }),
        ("the member index", |file| file.member_index = 1),
        ("the public key", |file| {
            file.public_key = vec![1; 48].into()
        }),
        ("the epoch", |file| file.epoch = 3),
    ];
    for (field, change) in cases {
        let text = refused(|_, file| change(file));
        assert!(text.contains(field), "{field}: {text}");
    }
}

#[test]
fn a_certificate_has_to_be_what_the_file_says() {
    let top = Case::new().file.blocks[1].hash;
    let committed = B256::repeat_byte(0xc0);
    let commit = |view, block, domain| CommitEntry {
        hash: block,
        height: Some(10),
        view,
        qc: encode_qc(&qc(view, block, domain)).unwrap(),
    };
    assert!(refused(|_, file| file.lock.domain = Domain::Commit).contains("Prepare"));
    assert!(refused(|_, file| file.lock.view = 562).contains("of view 563"));
    assert!(
        refused(|_, file| {
            let mut wire = file.lock.qc.to_vec();
            // Another view under the same signatures.
            wire[0] ^= 1;
            file.lock.qc = wire.into();
            file.lock.view ^= 1;
        })
        .contains("does not verify")
    );
    assert!(
        refused(|_, file| file.lock.qc = [&file.lock.qc[..], &[0]].concat().into())
            .contains("lock")
    );
    let text = refused(|_, file| file.commit = Some(commit(547, committed, Domain::Prepare)));
    assert!(text.contains("no commit certificate"), "{text}");
    for view in [563, 564] {
        let text = refused(|_, file| file.commit = Some(commit(view, committed, Domain::Commit)));
        assert!(text.contains("does not go with the lock"), "{text}");
    }
    let text = refused(|_, file| file.commit = Some(commit(550, top, Domain::Commit)));
    assert!(text.contains("lock_block"), "{text}");
    let text = refused(|_, file| file.commit.as_mut().unwrap().view = 546);
    assert!(text.contains("of view 547"), "{text}");
}

#[test]
fn the_blocks_have_to_be_the_locks_chain() {
    assert!(refused(|_, file| file.blocks.truncate(1)).contains("has to be the lock's"));
    assert!(refused(|_, file| file.blocks.swap(0, 1)).contains("whole"));
    assert!(refused(|_, file| _ = file.blocks.remove(0)).contains("whole"));
    assert!(refused(|_, file| file.blocks[1].number = 13).contains("holds block 12"));
    assert!(refused(|_, file| file.commit.as_mut().unwrap().height = Some(9)).contains("whole"));
    assert!(
        refused(|_, file| file.commit.as_mut().unwrap().height = Some(11)).contains("not above")
    );
    // A block between the two is not there.
    let text = refused(|case, file| {
        let (top, rlp) = block(13, B256::repeat_byte(5), 563);
        file.blocks.pop();
        put(&case.dir, file, 13, top, &rlp);
        file.lock = lock(563, top, Domain::Prepare);
    });
    assert!(text.contains("not a child"), "{text}");
    for (view, why) in [(560, "not above"), (564, "has to be the lock's")] {
        let text = refused(|case, file| {
            let (top, rlp) = block(12, file.blocks[0].hash, view);
            file.blocks.pop();
            put(&case.dir, file, 12, top, &rlp);
            file.lock = lock(563, top, Domain::Prepare);
        });
        assert!(text.contains(why), "{view}: {text}");
    }
}

#[test]
fn a_block_file_has_to_be_the_one_named() {
    let text = refused(|case, _| {
        let path = case.block_path(1);
        let mut raw = std::fs::read(&path).unwrap();
        *raw.last_mut().unwrap() ^= 1;
        std::fs::write(path, raw).unwrap();
    });
    assert!(text.contains("checksum"), "{text}");
    let text = refused(|case, _| {
        let path = case.block_path(1);
        let raw = std::fs::read(&path).unwrap();
        std::fs::write(path, [&raw[..], &[0]].concat()).unwrap();
    });
    assert!(text.contains("more than"), "{text}");
    let text = refused(|case, _| {
        let (path, away) = (case.block_path(1), case.dir.path().join("away"));
        std::fs::rename(&path, &away).unwrap();
        std::os::unix::fs::symlink(away, path).unwrap();
    });
    assert!(text.contains("block"), "{text}");
    // The bytes of another chain's answer, with a right checksum.
    let text = refused(|case, file| {
        let (_, rlp) = block(12, file.blocks[0].hash, 563);
        let hash = file.blocks[1].hash;
        let (entry, raw) = BlockEntry::of(12, hash, &rlp, B256::ZERO).unwrap();
        std::fs::write(case.dir.path().join(entry.file_name()), raw).unwrap();
        file.blocks[1] = entry;
    });
    assert!(text.contains("fork digest"), "{text}");
}

#[test]
fn the_limits_and_the_form_are_checked() {
    let cases: [Broken; 14] = [
        ("format", |file| file.format = "other".to_owned()),
        ("version 2", |file| file.version = 2),
        ("signed_up_to is 0", |file| file.signed_up_to = 0),
        ("0 records", |file| file.records.clear()),
        ("33 records", |file| {
            file.records = vec![file.records[1].clone(); 33]
        }),
        ("half named", |file| file.records[0].len = None),
        ("the text", |file| file.records[0].name = "../x".to_owned()),
        ("the text", |file| file.client.clear()),
        ("public key", |file| file.public_key = vec![1; 47].into()),
        ("certificate of 0", |file| file.lock.qc = Bytes::new()),
        ("lock_block", |file| file.lock_block = LockBlock::Missing),
        ("lock_block", |file| file.blocks.clear()),
        ("65 blocks", |file| {
            file.blocks = vec![file.blocks[0].clone(); MAX_BLOCKS + 1]
        }),
        ("bytes of blocks", |file| {
            file.blocks[0].len = 70_000_000;
            file.blocks = vec![file.blocks[0].clone(); 16];
        }),
    ];
    for (why, change) in cases {
        let text = refused(|_, file| change(file));
        assert!(text.contains(why), "{why}: {text}");
    }
    let text = refused(|_, file| file.blocks[0].len = u64::MAX);
    assert!(text.contains("bytes"), "{text}");
}

/// The JSON after `change`, its checksum made right again.
fn edited(change: impl FnOnce(&mut Value)) -> Result<HandoverFile, HandoverError> {
    let raw = encode(&mut Case::new().file).unwrap();
    let mut value: Value = serde_json::from_slice(&raw).unwrap();
    change(&mut value);
    value["checksum"] = json!(checksum(&value));
    decode(&serde_json::to_vec(&value).unwrap())
}

#[test]
fn the_json_is_read_strictly() {
    edited(|_| ()).unwrap();
    let mut file = Case::new().file;
    let raw = encode(&mut file).unwrap();
    let text = String::from_utf8(raw).unwrap();
    let decoded = |text: String| decode(text.as_bytes()).map_err(|error| error.to_string());
    // The checksum covers every member.
    let error = decoded(text.replace("\"created_at\": 1766500000", "\"created_at\": 1766500001"));
    assert!(error.unwrap_err().contains("checksum"));
    // One member twice, at the top and further in.
    for (once, twice) in [
        (
            "\"chain_id\": 4458",
            "\"chain_id\": 4458, \"chain_id\": 4458",
        ),
        ("\"vote\": 563", "\"vote\": 563, \"vote\": 563"),
    ] {
        assert!(text.contains(once));
        assert!(
            decoded(text.replace(once, twice))
                .unwrap_err()
                .contains("duplicate")
        );
    }
    assert!(decoded(format!("{text}x")).is_err());

    let raw: Value = serde_json::from_str(&text).unwrap();
    for name in raw.as_object().unwrap().keys() {
        let without = edited(|value| drop(value.as_object_mut().unwrap().remove(name)));
        // `edited` puts the checksum back.
        assert_eq!(without.is_ok(), name == "checksum", "{name}");
    }
    assert!(
        edited(|value| drop(
            value["signed_parts"]
                .as_object_mut()
                .unwrap()
                .remove("floor")
        ))
        .is_err()
    );
    assert!(edited(|value| value["new"] = json!(1)).is_err());
    assert!(edited(|value| value["lock"]["new"] = Value::Null).is_err());
    let upper = |value: &Value| json!(value.as_str().unwrap().to_uppercase().replace("0X", "0x"));
    assert!(edited(|value| value["public_key"] = upper(&value["public_key"])).is_err());
    assert!(edited(|value| value["chain_id"] = json!("4458")).is_err());
    assert!(edited(|value| value["chain_id"] = json!(4458.0)).is_err());
}

#[test]
fn a_file_of_a_halted_member_is_refused_by_name() {
    let halt = json!({ "block": B256::repeat_byte(7), "height": 9, "qc": null });
    let error = edited(|value| value["halted_execution"] = halt).unwrap_err();
    assert!(matches!(error, HandoverError::Halted(_)));
    assert!(error.to_string().contains("halted on a block"));
}

/// Tenure 8, epochs of 200 views: the first view of the next tenure, or of the next epoch
/// when that comes first.
#[test]
fn the_floor_is_above_all_that_was_signed() {
    let floor = |signed_up_to, floor| {
        let verified = Case::new()
            .check(|_, file| file.signed_up_to = signed_up_to)
            .unwrap();
        let passes = verified.check_floor(&member(), floor).is_ok();
        assert_eq!(passes, floor >= verified.least_floor(&member()));
        passes
    };
    assert!(floor(565, 568) && !floor(565, 567));
    assert!(floor(599, 600) && !floor(599, 599));
    assert!(floor(600, 601) && !floor(600, 600));
    // The lock is above what the file says was signed.
    assert!(floor(5, 568) && !floor(5, 567));
}

/// The sample that other clients read too. `member.json` beside it says whose it is.
#[test]
fn the_sample_is_the_one_kept() {
    let kept = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/handover/n42-26-1");
    let mut case = Case::new();
    let raw = encode(&mut case.file).unwrap();
    std::fs::write(case.dir.path().join(FILE_NAME), raw).unwrap();
    let mut names: Vec<_> = std::fs::read_dir(case.dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names.len(), 3);
    if std::env::var_os("N42_WRITE_SAMPLE").is_some() {
        std::fs::create_dir_all(&kept).unwrap();
        for name in &names {
            std::fs::copy(case.dir.path().join(name), kept.join(name)).unwrap();
        }
        let keys: Vec<_> = (member().validators.all_public_keys().iter())
            .map(|key| Bytes::from(key.to_bytes().to_vec()))
            .collect();
        let member = json!({
            "chain_id": 4458, "genesis_hash": GENESIS, "member_index": 2, "epoch_length": 200,
            "leader_tenure": 8, "rotate_on_timeout_from": 0, "profile1": true,
            "public_keys": keys, "least_floor": 568,
        });
        let member = serde_json::to_string_pretty(&member).unwrap() + "\n";
        std::fs::write(kept.with_file_name("n42-26-1-member.json"), member).unwrap();
    }
    for name in &names {
        let (made, there) = (case.dir.path().join(name), kept.join(name));
        assert!(
            std::fs::read(made).unwrap() == std::fs::read(there).unwrap(),
            "{name:?}"
        );
    }
    let verified = Handover::read(&kept).unwrap().verify(&member()).unwrap();
    verified.check_floor(&member(), 568).unwrap();
}

/// A file that n42-rs wrote: another tenure and epoch length, the lock on the committed
/// block, records this client doesn't know.
#[test]
fn a_file_of_another_client_is_read() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/handover");
    let raw = std::fs::read(dir.join("n42-rs-1-member.json")).unwrap();
    let theirs: Value = serde_json::from_slice(&raw).unwrap();
    let (chain_id, number) = (4458, |name: &str| theirs[name].as_u64().unwrap());
    assert_ne!(number("chain_id"), chain_id);
    let genesis_hash = theirs["genesis_hash"].as_str().unwrap().parse().unwrap();
    let infos: Vec<_> = (theirs["public_keys"].as_array().unwrap().iter())
        .map(|key| {
            let key: Bytes = key.as_str().unwrap().parse().unwrap();
            ValidatorInfo {
                address: Address::ZERO,
                bls_public_key: n42_primitives::BlsPublicKey::from_bytes(
                    key[..].try_into().unwrap(),
                )
                .unwrap(),
                p2p_peer_id: None,
            }
        })
        .collect();
    let member = Member {
        chain_id: number("chain_id"),
        genesis_hash,
        signing: ConsensusSigningProfile::H2V4(H2V4ChainIdentity {
            chain_id: number("chain_id"),
            genesis_hash,
        }),
        validators: ValidatorSet::new(&infos, 1),
        index: number("member_index") as u32,
        schedule: LeaderSchedule {
            tenure: number("leader_tenure"),
            rotate_on_timeout_from: Some(0),
        },
        epoch_length: number("epoch_length"),
        profile1: true,
    };
    let read = Handover::read(&dir.join("n42-rs-1")).unwrap();
    let verified = read.verify(&member).unwrap();
    let least = number("least_floor");
    verified.check_floor(&member, least).unwrap();
    verified.check_floor(&member, least - 1).unwrap_err();
    assert_eq!(verified.lock_block, LockBlock::Committed);
}
