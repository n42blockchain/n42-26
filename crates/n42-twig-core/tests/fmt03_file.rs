//! Streams an FMT_03_TOMBSTONE file through the reader and prints what it
//! recomputed. A scale test for the reader: nothing is written anywhere.
//!
//! `N42_FMT03_FILE` names the file; `N42_FMT03_EXPECT`, when set, is
//! `chain,genesis,block,block_hash,root,next_slot,live,dead_slots` (hashes
//! as hex, with or without 0x) and every field must match. `dead_slots` is
//! every slot that is not live: kind-0 and kind-2 records plus 2048 per
//! kind-3 dead twig.
//!
//! `cargo test --release -p n42-twig-core --test fmt03_file -- --ignored --nocapture`

use n42_twig_core::qmdb_leaf_tree::QmdbLeafTree;
use std::io::BufReader;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
#[ignore = "needs N42_FMT03_FILE"]
fn an_fmt03_file_streams_to_its_root() {
    let path = std::env::var("N42_FMT03_FILE").expect("N42_FMT03_FILE");
    let file = std::fs::File::open(&path).expect("open");
    let started = std::time::Instant::now();
    let (mut tree, header, counts) =
        QmdbLeafTree::read_fmt03(BufReader::with_capacity(1 << 20, file))
            .unwrap_or_else(|e| panic!("the reader refuses {path}: {e}"));
    let read_ms = started.elapsed().as_millis();
    let root = tree.root();
    println!(
        "chain {} genesis 0x{} block {} hash 0x{}",
        header.chain_id,
        hex(&header.genesis_hash),
        header.block_number,
        hex(&header.block_hash)
    );
    println!(
        "header root 0x{} recomputed root 0x{} next_slot {} twigs {} live {}",
        hex(&header.root),
        hex(&root),
        header.next_slot,
        header.twigs,
        header.live
    );
    println!(
        "counts {counts:?}; tree next_slot {} entries {}",
        tree.next_slot(),
        tree.len()
    );
    println!("read in {read_ms} ms");
    assert_eq!(root, header.root, "the tree's root is the header's");
    if let Ok(expect) = std::env::var("N42_FMT03_EXPECT") {
        let fields: Vec<String> = expect
            .split(',')
            .map(|f| f.trim().trim_start_matches("0x").to_lowercase())
            .collect();
        assert_eq!(fields.len(), 8, "N42_FMT03_EXPECT has 8 fields");
        assert_eq!(header.chain_id.to_string(), fields[0], "chain");
        assert_eq!(hex(&header.genesis_hash), fields[1], "genesis");
        assert_eq!(header.block_number.to_string(), fields[2], "block");
        assert_eq!(hex(&header.block_hash), fields[3], "block hash");
        assert_eq!(hex(&root), fields[4], "root");
        assert_eq!(header.next_slot.to_string(), fields[5], "next slot");
        assert_eq!(counts.live.to_string(), fields[6], "live");
        let dead = counts.dead_with_payload
            + counts.tombstones
            + counts.dead_twigs * n42_twig_core::TWIG_SIZE as u64;
        assert_eq!(dead.to_string(), fields[7], "dead slots");
        println!("all 8 expected fields match");
    }
}
