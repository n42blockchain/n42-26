//! The root of an ordered trie (a block's transactions root) made on the
//! rayon pool.
//!
//! `alloy_trie::root::ordered_trie_root_with_encoder` feeds one
//! `HashBuilder` leaf by leaf: for a full block of 190,000 transactions that
//! is about 150 ms of one thread, which the builder waits for at the finish
//! once everything else is parallel. Here the trie is built recursively over
//! the sorted keys: every branch with enough leaves under it makes its
//! sixteen children on the pool, every leaf's value is encoded on the pool.
//! The nodes are the Merkle Patricia trie's own (leaf, extension, branch;
//! hex-prefix paths; a child of fewer than 32 bytes inlined, others by
//! keccak), so the root is the same; the tests check it against alloy's.
//!
//! The keys of an ordered trie, the RLP encodings of 0, 1, 2, ..., are
//! prefix-free, so no branch carries a value.

use alloy_primitives::{B256, keccak256};

/// The root of the empty trie.
const EMPTY_ROOT: B256 =
    alloy_primitives::b256!("56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421");

/// Branches with at least this many leaves under them make their children
/// on the pool.
const PARALLEL_FROM: usize = 2048;

/// The root of the ordered trie of `count` items, item `i` under key
/// `rlp(i)` with the value `encode(i)` writes: what
/// `ordered_trie_root_with_encoder` gives for the same items.
pub fn ordered_trie_root_parallel<F>(count: usize, encode: F) -> B256
where
    F: Fn(usize, &mut Vec<u8>) + Sync,
{
    use rayon::prelude::*;
    if count == 0 {
        return EMPTY_ROOT;
    }
    let mut leaves: Vec<(Vec<u8>, Vec<u8>)> = (0..count)
        .into_par_iter()
        .with_min_len(1024)
        .map(|i| {
            let mut value = Vec::with_capacity(160);
            encode(i, &mut value);
            (nibbles(&rlp_index(i as u64)), value)
        })
        .collect();
    leaves.par_sort_unstable_by(|a, b| a.0.cmp(&b.0));
    keccak256(node(&leaves, 0))
}

/// The RLP encoding of an index.
fn rlp_index(i: u64) -> Vec<u8> {
    match i {
        0 => vec![0x80],
        1..=0x7f => vec![i as u8],
        _ => {
            let bytes = i.to_be_bytes();
            let skip = bytes.iter().take_while(|b| **b == 0).count();
            let mut out = vec![0x80 + (8 - skip) as u8];
            out.extend_from_slice(&bytes[skip..]);
            out
        }
    }
}

fn nibbles(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().flat_map(|b| [b >> 4, b & 0x0f]).collect()
}

/// The hex-prefix encoding of `path`.
fn hex_prefix(path: &[u8], leaf: bool) -> Vec<u8> {
    let odd = path.len() % 2 == 1;
    let flag = (if leaf { 2 } else { 0 }) + u8::from(odd);
    let mut out = Vec::with_capacity(path.len() / 2 + 1);
    let rest = if odd {
        out.push(flag << 4 | path[0]);
        &path[1..]
    } else {
        out.push(flag << 4);
        path
    };
    out.extend(rest.chunks(2).map(|pair| pair[0] << 4 | pair[1]));
    out
}

fn length_prefix(out: &mut Vec<u8>, len: usize, short: u8, long: u8) {
    if len < 56 {
        out.push(short + len as u8);
    } else {
        let bytes = (len as u64).to_be_bytes();
        let skip = bytes.iter().take_while(|b| **b == 0).count();
        out.push(long + (8 - skip) as u8);
        out.extend_from_slice(&bytes[skip..]);
    }
}

fn rlp_string(out: &mut Vec<u8>, bytes: &[u8]) {
    if bytes.len() == 1 && bytes[0] < 0x80 {
        out.push(bytes[0]);
    } else {
        length_prefix(out, bytes.len(), 0x80, 0xb7);
        out.extend_from_slice(bytes);
    }
}

fn rlp_list(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 9);
    length_prefix(&mut out, payload.len(), 0xc0, 0xf7);
    out.extend_from_slice(payload);
    out
}

/// A child as its parent holds it: inline under 32 bytes, else its keccak.
fn child_ref(out: &mut Vec<u8>, child: &[u8]) {
    if child.len() < 32 {
        out.extend_from_slice(child);
    } else {
        rlp_string(out, keccak256(child).as_slice());
    }
}

/// The RLP of the node over `leaves` (sorted, at least one, sharing their
/// first `depth` nibbles).
fn node(leaves: &[(Vec<u8>, Vec<u8>)], depth: usize) -> Vec<u8> {
    if let [(key, value)] = leaves {
        let mut payload = Vec::with_capacity(value.len() + 48);
        rlp_string(&mut payload, &hex_prefix(&key[depth..], true));
        rlp_string(&mut payload, value);
        return rlp_list(&payload);
    }
    let (first, last) = (&leaves[0].0, &leaves[leaves.len() - 1].0);
    let common = first[depth..]
        .iter()
        .zip(&last[depth..])
        .take_while(|(a, b)| a == b)
        .count();
    if common > 0 {
        let branch = node(leaves, depth + common);
        let mut payload = Vec::with_capacity(48);
        rlp_string(
            &mut payload,
            &hex_prefix(&first[depth..depth + common], false),
        );
        child_ref(&mut payload, &branch);
        return rlp_list(&payload);
    }
    // A branch: the leaves grouped by their nibble at `depth`.
    let mut groups: Vec<&[(Vec<u8>, Vec<u8>)]> = vec![&[]; 16];
    let mut rest = leaves;
    while let Some((key, _)) = rest.first() {
        let nibble = key[depth];
        let end = rest.partition_point(|(k, _)| k[depth] <= nibble);
        groups[nibble as usize] = &rest[..end];
        rest = &rest[end..];
    }
    let children: Vec<Option<Vec<u8>>> = if leaves.len() >= PARALLEL_FROM {
        use rayon::prelude::*;
        groups
            .par_iter()
            .map(|group| (!group.is_empty()).then(|| node(group, depth + 1)))
            .collect()
    } else {
        groups
            .iter()
            .map(|group| (!group.is_empty()).then(|| node(group, depth + 1)))
            .collect()
    };
    let mut payload = Vec::with_capacity(16 * 33 + 1);
    for child in &children {
        match child {
            Some(child) => child_ref(&mut payload, child),
            None => payload.push(0x80),
        }
    }
    payload.push(0x80);
    rlp_list(&payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(i: usize, len: usize) -> Vec<u8> {
        (0..len).map(|k| (i * 31 + k * 7) as u8).collect()
    }

    /// Equal to alloy's root for item counts around every key-length bound
    /// and values short enough to be inlined as well as long ones.
    #[test]
    fn the_parallel_root_equals_alloys() {
        for count in [
            0usize, 1, 2, 3, 16, 127, 128, 129, 255, 256, 257, 1_000, 4_097, 65_535, 65_537, 70_000,
        ] {
            for len in [1usize, 3, 40, 150] {
                let items: Vec<Vec<u8>> = (0..count).map(|i| value(i, len)).collect();
                let theirs =
                    alloy_consensus::proofs::ordered_trie_root_with_encoder(&items, |item, out| {
                        out.extend_from_slice(item)
                    });
                let ours =
                    ordered_trie_root_parallel(count, |i, out| out.extend_from_slice(&items[i]));
                assert_eq!(ours, theirs, "{count} items of {len} bytes");
            }
        }
    }

    /// Timing at a full block (190,476 values of a transfer's size), the
    /// serial root against the parallel one:
    /// `cargo test --release -p n42-execution --lib ordered_root -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn timing_at_a_full_block() {
        let count = 190_476;
        let items: Vec<Vec<u8>> = (0..count).map(|i| value(i, 148)).collect();
        for _ in 0..3 {
            let started = std::time::Instant::now();
            let theirs =
                alloy_consensus::proofs::ordered_trie_root_with_encoder(&items, |item, out| {
                    out.extend_from_slice(item)
                });
            let serial = started.elapsed();
            let started = std::time::Instant::now();
            let ours = ordered_trie_root_parallel(count, |i, out| out.extend_from_slice(&items[i]));
            let parallel = started.elapsed();
            assert_eq!(ours, theirs);
            println!(
                "ORDERED_ROOT count={count} serial_ms={:.1} parallel_ms={:.1}",
                serial.as_secs_f64() * 1e3,
                parallel.as_secs_f64() * 1e3
            );
        }
    }
}
