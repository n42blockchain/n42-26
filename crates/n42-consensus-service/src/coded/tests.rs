use super::*;
use alloy_primitives::Address;
use n42_chainspec::ValidatorInfo;

/// The leader of this view is member 3 (one view a leader).
const V: u64 = 10;
const LEADER: u32 = 3;

fn key(member: u32) -> BlsSecretKey {
    BlsSecretKey::from_bytes(&[member as u8 + 1; 32]).expect("a key")
}

fn validators() -> ValidatorSet {
    let infos: Vec<_> = (0..7)
        .map(|member| ValidatorInfo {
            address: Address::with_last_byte(member as u8),
            bls_public_key: key(member).public_key(),
            p2p_peer_id: None,
        })
        .collect();
    let set = ValidatorSet::new(&infos, 2);
    assert_eq!(LeaderSelector::leader_for_view(V, &set), LEADER);
    set
}

fn voter(me: u32, validators: &ValidatorSet) -> Shards<'_> {
    Shards {
        me,
        validators,
        blocks: Vec::new(),
    }
}

fn block(len: usize) -> Vec<u8> {
    (0..len).map(|at| (at * 31 + at / 257) as u8).collect()
}

fn coded(view: u64, block: &[u8], mix: bool) -> Vec<[Message; SHARDS]> {
    let id = *blake3::hash(block).as_bytes();
    let frames = 0..block.len().div_ceil(FRAME);
    let key = key(LeaderSelector::leader_for_view(view, &validators()));
    frames
        .map(|frame| encode(&key, view, &id, block, frame, mix))
        .collect()
}

/// Gives `voter` the shards of `places`, each from its owner, its own from
/// the leader, and returns what comes out.
fn feed(
    voter: &mut Shards<'_>,
    frames: &[[Message; SHARDS]],
    places: &[usize],
) -> Result<Option<Vec<u8>>, &'static str> {
    let mut out = None;
    for messages in frames {
        for place in places {
            let own = owner(*place, LEADER) == voter.me;
            let from = if own { LEADER } else { owner(*place, LEADER) };
            let taken = voter.take(from, &messages[*place], V, Instant::now())?;
            assert_eq!(taken.pass_on, own);
            if let Some(whole) = voter.rebuild(taken.view, taken.frame)? {
                assert!(out.replace(whole).is_none(), "a block comes out once");
            }
        }
    }
    Ok(out)
}

#[test]
fn any_four_shards_rebuild_the_block() {
    let set = validators();
    for len in [1, 5, FRAME - 1, FRAME, 2 * FRAME + 3] {
        let block = block(len);
        let frames = coded(V, &block, false);
        for (a, b) in (0..SHARDS).flat_map(|a| (a + 1..SHARDS).map(move |b| (a, b))) {
            let four: Vec<_> = (0..SHARDS).filter(|p| *p != a && *p != b).collect();
            let mut voter = voter(0, &set);
            assert!(feed(&mut voter, &frames, &four[..3]).unwrap().is_none());
            assert_eq!(
                feed(&mut voter, &frames, &four[3..]).unwrap().as_ref(),
                Some(&block)
            );
            // The two late ones change nothing.
            assert!(feed(&mut voter, &frames, &[a, b]).unwrap().is_none());
        }
    }
}

#[test]
fn two_members_that_send_garbage_dont_stop_the_block() {
    let set = validators();
    let block = block(FRAME + 9);
    let frames = coded(V, &block, false);
    let mut voter = voter(0, &set);
    for messages in &frames {
        for place in [4, 5] {
            let mut garbage = messages[place].as_ref().clone();
            *garbage.last_mut().unwrap() ^= 1;
            let from = owner(place, LEADER);
            let refused = voter.take(from, &Arc::new(garbage), V, Instant::now());
            assert_eq!(refused.err(), Some("hash"));
        }
    }
    assert_eq!(
        feed(&mut voter, &frames, &[0, 1, 2, 3]).unwrap(),
        Some(block)
    );
}

#[test]
fn a_mixed_encoding_is_refused_whichever_shards_come_first() {
    let set = validators();
    // One frame: the changed shard is among the four, or is computed again.
    let frames = coded(V, &block(1000), true);
    for four in [[0, 1, 2, 3], [0, 1, 2, 4], [2, 3, 4, 5]] {
        let mut voter = voter(0, &set);
        assert!(feed(&mut voter, &frames, &four).is_err());
        assert!(voter.blocks[0].closed && voter.blocks[0].bytes.is_empty());
        // Nothing comes out later, and nothing more is kept.
        assert_eq!(feed(&mut voter, &frames, &[0, 1, 2, 3, 4, 5]), Ok(None));
        assert!(voter.blocks[0].frames[0].shards.iter().all(Option::is_none));
    }
}

#[test]
fn what_the_seats_and_the_signature_dont_allow_is_refused() {
    let set = validators();
    let block = block(100);
    let good = coded(V, &block, false).remove(0);
    let mut voter = voter(0, &set);
    let mut refused = |from: u32, message: &[u8], current: u64| {
        let result = voter.take(from, &Arc::new(message.to_vec()), current, Instant::now());
        assert!(voter.blocks.is_empty(), "nothing is kept");
        result.err()
    };
    let changed = |at: usize, bytes: &[u8]| {
        let mut message = good[1].as_ref().clone();
        message[at..at + bytes.len()].copy_from_slice(bytes);
        message
    };
    // Another member's shard, the leader's name for a seat, a later or an
    // earlier view.
    assert_eq!(refused(5, &good[1], V), Some("sender"));
    assert_eq!(refused(1, &good[1], V + 1), Some("view"));
    assert_eq!(refused(1, &good[1], V - VIEWS), Some("view"));
    // Lengths, frames and places that don't fit.
    let far = (MAX_BLOCK_DIRECT_SIZE as u64 + 1).to_le_bytes();
    assert_eq!(refused(1, &changed(48, &far), V), Some("malformed"));
    assert_eq!(
        refused(1, &changed(48, &0u64.to_le_bytes()), V),
        Some("malformed")
    );
    assert_eq!(
        refused(1, &changed(56, &1u32.to_le_bytes()), V),
        Some("malformed")
    );
    assert_eq!(refused(1, &changed(HEAD, &[6]), V), Some("malformed"));
    assert_eq!(
        refused(1, &good[1][..good[1].len() - 1], V),
        Some("malformed")
    );
    assert_eq!(refused(1, &good[1][..HEAD], V), Some("malformed"));
    // A list the leader didn't sign.
    assert_eq!(refused(1, &changed(HASHES, &[0; 32]), V), Some("signature"));
    assert_eq!(refused(1, &changed(SIGNED, &[0; 96]), V), Some("signature"));
    // The leader keeps no shards of its own block.
    let mut leader = Shards {
        me: LEADER,
        validators: &set,
        blocks: Vec::new(),
    };
    assert_eq!(
        leader.take(1, &good[1], V, Instant::now()).err(),
        Some("sender")
    );
}

#[test]
fn one_block_a_view_and_old_views_go() {
    let set = validators();
    let first = coded(V, &block(100), false).remove(0);
    let second = coded(V, &block(101), false).remove(0);
    let mut voter = voter(0, &set);
    let now = Instant::now();
    voter.take(1, &first[1], V, now).unwrap();
    let refused = voter.take(2, &second[2], V, now).err();
    assert_eq!(refused, Some("second block of the view"));
    // Member 4 leads the next view.
    let next = coded(V + 1, &block(100), false).remove(0);
    voter.take(1, &next[1], V, now).unwrap();
    assert_eq!(voter.blocks.len(), 2);
    voter.take(2, &next[2], V + 1, now).unwrap();
    assert_eq!(voter.blocks.len(), 1);
    assert_eq!(voter.blocks[0].view, V + 1);
}

#[test]
fn missing_shards_are_asked_for_once_and_answered_once() {
    let set = validators();
    let block = block(2 * FRAME);
    let frames = coded(V, &block, false);
    let mut voter = voter(0, &set);
    let start = Instant::now();
    voter.take(1, &frames[0][1], V, start).unwrap();
    let last = start + ASK_AFTER / 2;
    voter.take(2, &frames[0][2], V, last).unwrap();
    // The silence counts from the last shard.
    assert!(voter.asks(start + ASK_AFTER).is_empty());
    let asks = voter.asks(last + ASK_AFTER);
    assert_eq!(asks.len(), 2, "one a frame, also for one without any shard");
    assert!(voter.asks(last + 9 * ASK_AFTER).is_empty());
    assert_eq!(voter.asked(V), 2);

    let id = *blake3::hash(&block).as_bytes();
    let mut sent = VecDeque::from([(id, frames, HashSet::new())]);
    let peer = PeerId::random();
    let mut whole = None;
    for ((leader, request), wanted) in asks.iter().zip([2, 4]) {
        assert_eq!(*leader, LEADER);
        let answers = answer(&mut sent, peer, request);
        assert_eq!(answers.len(), wanted);
        assert!(answer(&mut sent, peer, request).is_empty());
        for message in answers {
            let taken = voter.take(LEADER, &message, V, last).unwrap();
            whole = voter.rebuild(taken.view, taken.frame).unwrap().or(whole);
        }
    }
    assert_eq!(whole, Some(block));
    let unknown = ask(&[9; 32], 0, &Default::default());
    assert!(answer(&mut sent, peer, &unknown).is_empty());
    let beyond = ask(&id, 2, &Default::default());
    assert!(answer(&mut sent, PeerId::random(), &beyond).is_empty());
}

#[test]
fn the_switches_are_refused_on_profile1_and_outside_the_bench() {
    for switch in [SWITCH, RATE] {
        let refusal = |profile1: bool, unsafe_bench: bool| {
            refusal_from(profile1, |name| {
                let on = name == switch || (unsafe_bench && name == "N42_BENCH_UNSAFE");
                on.then(|| "1".to_owned())
            })
        };
        assert_eq!(refusal(false, true), None);
        assert!(refusal(true, true).is_some());
        assert!(refusal(false, false).is_some());
    }
    assert_eq!(refusal_from(true, |_| None), None);
}
