use super::*;
use alloy_primitives::Address;
use n42_chainspec::ValidatorInfo;

const CHAIN: u64 = 4462;
/// The leader of this view is member 3 (one view a leader).
const V: u64 = 10;
const LEADER: u32 = 3;
/// A message of one frame: where its shard begins.
const BODY: usize = PATH;

fn key(member: u32) -> BlsSecretKey {
    BlsSecretKey::from_bytes(&[member as u8 + 1; 32]).expect("a key")
}

fn validators() -> &'static ValidatorSet {
    static SET: OnceLock<ValidatorSet> = OnceLock::new();
    SET.get_or_init(|| {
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
    })
}

fn voter(me: u32) -> Shards<'static> {
    Shards {
        chain: CHAIN,
        me,
        validators: validators(),
        blocks: Vec::new(),
    }
}

fn block(len: usize) -> Vec<u8> {
    (0..len).map(|at| (at * 31 + at / 257) as u8).collect()
}

fn coded(view: u64, block: &[u8], mix: bool) -> Vec<[Message; SHARDS]> {
    let leader = LeaderSelector::leader_for_view(view, validators());
    encode(CHAIN, &key(leader), view, &[7; 32], block, mix)
}

/// Gives `voter` a shard as it comes on a sound network: its own from the
/// leader, another from its owner.
fn give_one(voter: &mut Shards<'_>, message: &Message) -> Result<Rebuilt, &'static str> {
    let place = message[HEAD + 4] as usize;
    let own = owner(place, LEADER) == voter.me;
    let from = if own { LEADER } else { owner(place, LEADER) };
    let taken = voter.take(from, message, V, Instant::now())?;
    assert_eq!(taken.pass_on, own);
    voter.rebuild(&taken.root, taken.frame)
}

fn fours() -> impl Iterator<Item = (Vec<usize>, Vec<usize>)> {
    (0..1u32 << SHARDS)
        .filter(|set| set.count_ones() as usize == DATA)
        .map(|set| (0..SHARDS).partition(|place| set & (1 << place) != 0))
}

#[test]
fn any_four_shards_rebuild_the_block() {
    for len in [1, 5, FRAME - 1, FRAME, 2 * FRAME + 3] {
        let block = block(len);
        let frames = coded(V, &block, false);
        for (four, late) in fours() {
            let mut voter = voter(0);
            let mut out = Vec::new();
            for messages in &frames {
                let mut made = false;
                for place in &four {
                    let rebuilt = give_one(&mut voter, &messages[*place]).unwrap();
                    // Its own shard is made here when the leader kept it back.
                    if let Some(own) = rebuilt.own {
                        assert!(late.contains(&0), "place 0 is this voter's");
                        assert_eq!(own, messages[0]);
                        made = true;
                    }
                    out.extend(rebuilt.block);
                }
                assert_eq!(made, late.contains(&0));
                // The late ones are of no use any more.
                for place in &late {
                    let refused = give_one(&mut voter, &messages[*place]).err();
                    assert_eq!(refused, Some("repeated"));
                }
            }
            assert!(out == [&block[..]], "the block comes out once");
        }
    }
}

#[test]
fn two_members_that_send_garbage_dont_stop_the_block() {
    let block = block(FRAME + 9);
    let frames = coded(V, &block, false);
    let mut voter = voter(0);
    let mut out = Vec::new();
    for (frame, messages) in frames.iter().enumerate() {
        for place in [4, 5] {
            let mut garbage = messages[place].as_ref().clone();
            *garbage.last_mut().unwrap() ^= 1;
            let refused = give_one(&mut voter, &Arc::new(garbage)).err();
            // Its fault, not the leader's: nothing more is taken from it.
            let why = ["doesn't fit the root", "sender of a shard that didn't fit"][frame];
            assert_eq!(refused, Some(why));
            assert!(give_one(&mut voter, &messages[place]).is_err());
        }
        for message in &messages[..4] {
            out.extend(give_one(&mut voter, message).unwrap().block);
        }
    }
    assert!(out == [block]);
}

#[test]
fn made_up_shards_are_refused_by_every_choice_of_four() {
    let block = block(FRAME + 1000);
    let frames = coded(V, &block, true);
    for (four, late) in fours() {
        let mut voter = voter(0);
        for place in &four[..3] {
            assert!(give_one(&mut voter, &frames[1][*place]).is_ok());
        }
        let refused = give_one(&mut voter, &frames[1][four[3]]).err();
        assert_eq!(
            refused,
            Some("the shards are no coding of the signed block")
        );
        for place in late {
            assert_eq!(
                give_one(&mut voter, &frames[1][place]).err(),
                Some("bad root")
            );
        }
        assert_eq!(give_one(&mut voter, &frames[0][0]).err(), Some("bad root"));
        assert!(voter.asks(V, Instant::now() + ASK_AFTER).is_empty());
        // The root is bad, not the block: a sound root of it passes.
        let mut out = Vec::new();
        for message in coded(V, &block, false).iter().flat_map(|frame| &frame[..4]) {
            out.extend(give_one(&mut voter, message).unwrap().block);
        }
        assert!(out == [&block[..]]);
    }
}

#[test]
fn shards_that_dont_make_the_named_block_are_refused() {
    // Sound shards under a list that names the hash of another block.
    let mut head = coded(V, &block(100), false)[0][0][..SIGNED].to_vec();
    head[56] ^= 1;
    let signature = key(LEADER).sign(&head).to_bytes();
    head.extend_from_slice(&signature);
    let mut voter = voter(0);
    let mut last = None;
    for message in &coded(V, &block(100), false)[0][..4] {
        let mut message = message.as_ref().clone();
        message[..HEAD].copy_from_slice(&head);
        last = Some(give_one(&mut voter, &Arc::new(message)));
    }
    assert!(last.unwrap().is_err());
}

#[test]
fn two_roots_of_a_view_are_kept_and_a_third_refused() {
    let [first, second, third] = [100, 101, 102].map(|len| coded(V, &block(len), false).remove(0));
    let mut voter = voter(0);
    assert!(give_one(&mut voter, &first[1]).is_ok());
    assert!(give_one(&mut voter, &second[1]).is_ok());
    assert_eq!(
        give_one(&mut voter, &third[1]).err(),
        Some("third root of the view")
    );
    // Both signatures are there as evidence, and either root can come whole.
    assert!(voter.blocks[0].head[..] == first[0][..HEAD]);
    assert!(voter.blocks[1].head[..] == second[0][..HEAD]);
    for (messages, len) in [(second, 101), (first, 100)] {
        let mut out = Vec::new();
        for place in [0, 2, 3] {
            out.extend(give_one(&mut voter, &messages[place]).unwrap().block);
        }
        assert!(out == [block(len)]);
    }
}

#[test]
fn what_the_seats_and_the_signature_dont_allow_is_refused() {
    let good = coded(V, &block(100), false).remove(0);
    let mut voter = voter(0);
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
    // Another member's shard, a view gone by, one too far ahead.
    assert_eq!(refused(5, &good[1], V), Some("sender"));
    assert_eq!(refused(1, &good[1], V + 1), Some("view"));
    assert_eq!(refused(1, &good[1], V - VIEWS), Some("view"));
    // Lengths, counts and places that don't fit, however large.
    let far = (MAX_BLOCK_DIRECT_SIZE as u64 + 1).to_le_bytes();
    let malformed = [
        changed(88, &far),
        changed(88, &u64::MAX.to_le_bytes()),
        changed(88, &0u64.to_le_bytes()),
        changed(96, &u32::MAX.to_le_bytes()),
        changed(100, &[3, 6]),
        changed(HEAD, &1u32.to_le_bytes()),
        changed(HEAD, &u32::MAX.to_le_bytes()),
        changed(HEAD + 4, &[6]),
        good[1][..good[1].len() - 1].to_vec(),
        good[1][..HEAD].to_vec(),
        TAG.to_vec(),
    ];
    for message in malformed {
        assert_eq!(refused(1, &message, V), Some("malformed"));
    }
    // A block over the limit, though all else fits: its last frame of one byte.
    let len = MAX_BLOCK_DIRECT_SIZE + 1;
    let frames = len.div_ceil(FRAME);
    let mut large = good[1][..PATH].to_vec();
    large[88..96].copy_from_slice(&(len as u64).to_le_bytes());
    large[96..100].copy_from_slice(&(frames as u32).to_le_bytes());
    large[HEAD..HEAD + 4].copy_from_slice(&(frames as u32 - 1).to_le_bytes());
    large.resize(PATH + 32 * depth(frames) + shard_len(len, frames - 1), 0);
    assert_eq!(refused(1, &large, V), Some("malformed"));
    // Another chain, and what the leader didn't sign.
    assert_eq!(
        refused(1, &changed(8, &1u64.to_le_bytes()), V),
        Some("chain")
    );
    assert_eq!(refused(1, &changed(24, &[0; 32]), V), Some("signature"));
    assert_eq!(
        refused(1, &changed(SIGNED - 32, &[0; 32]), V),
        Some("signature")
    );
    assert_eq!(refused(1, &changed(SIGNED, &[0; 96]), V), Some("signature"));
    // The leader takes no shards of its own block.
    let mut leader = self::voter(LEADER);
    let refused = leader.take(1, &good[1], V, Instant::now()).err();
    assert_eq!(refused, Some("sender"));
}

#[test]
fn a_shard_proves_its_frame_and_its_hashes() {
    let frames = coded(V, &block(2 * FRAME + 1), false);
    let path = PATH..PATH + 64;
    for (at, by) in [
        (HASHES, 1),
        (path.start, 1),
        (path.end - 1, 1),
        (path.end, 1),
    ] {
        let mut voter = voter(0);
        assert!(give_one(&mut voter, &frames[0][0]).is_ok());
        let mut message = frames[0][1].as_ref().clone();
        message[at] ^= by;
        let refused = give_one(&mut voter, &Arc::new(message)).err();
        assert_eq!(refused, Some("doesn't fit the root"));
    }
    // A shard of frame 1 named as one of frame 0.
    let mut message = frames[1][1].as_ref().clone();
    message[HEAD] = 0;
    let refused = give_one(&mut voter(0), &Arc::new(message)).err();
    assert_eq!(refused, Some("doesn't fit the root"));
}

#[test]
fn what_is_kept_is_bounded_and_the_farthest_goes_first() {
    let mut voter = voter(0);
    let now = Instant::now();
    let mut feed = |view: u64, len: usize, current: u64| {
        let message = Arc::clone(&coded(view, &block(len), false)[0][1]);
        let place_owner = owner(1, LeaderSelector::leader_for_view(view, validators()));
        voter.take(place_owner, &message, current, now).unwrap();
    };
    for (view, len) in [(V, 100), (V + 1, 100), (V, 101), (V + 2, 100)] {
        feed(view, len, V);
    }
    let views = |voter: &Shards<'_>| -> Vec<(u64, usize)> {
        voter
            .blocks
            .iter()
            .map(|block| (block.view, block.len))
            .collect()
    };
    assert_eq!(
        views(&voter),
        [(V, 100), (V + 1, 100), (V, 101), (V + 2, 100)]
    );
    let one = BODY + 26;
    voter.trim(V, 3 * one);
    assert_eq!(views(&voter), [(V, 100), (V + 1, 100), (V, 101)]);
    voter.trim(V, 2 * one);
    assert_eq!(views(&voter), [(V, 100), (V, 101)]);
    voter.trim(V, 0);
    assert_eq!(views(&voter), [(V, 100)]);
    // A view gone by goes with the next shard.
    let next = coded(V + 1, &block(100), false).remove(0);
    let from = owner(1, LeaderSelector::leader_for_view(V + 1, validators()));
    voter.take(from, &next[1], V + 1, now).unwrap();
    assert_eq!(views(&voter), [(V + 1, 100)]);
}

#[test]
fn missing_shards_are_asked_for_in_turn_and_given_once() {
    let block = block(2 * FRAME);
    let frames = coded(V, &block, false);
    let mut voter = voter(0);
    let start = Instant::now();
    voter.take(1, &frames[0][1], V, start).unwrap();
    let mut now = start + ASK_AFTER / 2;
    voter.take(2, &frames[0][2], V, now).unwrap();
    // The silence counts from the last shard.
    assert!(voter.asks(V, start + ASK_AFTER).is_empty());
    // A member not asked may not bring the shard of another.
    assert_eq!(voter.take(4, &frames[0][0], V, now).err(), Some("sender"));
    let mut seats = Vec::new();
    let mut first = Vec::new();
    for _ in 0..7 {
        now += ASK_AFTER;
        assert!(voter.asks(V + 1, now).is_empty(), "not for a view gone by");
        let asks = voter.asks(V, now);
        assert_eq!(asks.len(), 2, "one a frame, also for one without any shard");
        assert!(
            voter.asks(V, now).is_empty(),
            "not again before the next silence"
        );
        assert_eq!(asks[0].0, asks[1].0);
        seats.push(asks[0].0);
        first.push(asks);
    }
    // The leader first, then the others by seat, then round again.
    assert_eq!(seats, [LEADER, 1, 2, 4, 5, 6, LEADER]);

    // Member 4 has the block whole and answers.
    let mut other = self::voter(4);
    for message in frames.iter().flat_map(|frame| &frame[2..]) {
        give_one(&mut other, message).unwrap();
    }
    let mut out = Vec::new();
    for ((_, request), wanted) in first[3].iter().zip([2, 4]) {
        let answers = other.answer(0, request);
        assert_eq!(answers.len(), wanted);
        assert!(other.answer(0, request).is_empty(), "none given twice");
        for message in answers {
            let taken = voter.take(4, &message, V, now).unwrap();
            out.extend(voter.rebuild(&taken.root, taken.frame).unwrap().block);
        }
    }
    assert!(out == [block]);
    assert!(voter.asks(V, now + ASK_AFTER).is_empty());
    // A root or a frame that isn't there.
    assert!(
        other
            .answer(1, &ask(&[9; 32], 0, &Default::default()))
            .is_empty()
    );
    let root = root(&frames[0][0]);
    assert!(
        other
            .answer(1, &ask(root, 2, &Default::default()))
            .is_empty()
    );
    assert!(
        other
            .answer(1, &ask(root, usize::MAX, &Default::default()))
            .is_empty()
    );
}

/// The leader gives shards to three members only, one of them bad: that one
/// passes its shard on to some, and the leader answers one of the others or
/// none. Whatever they choose, all honest members have the block or none.
#[test]
fn a_block_kept_from_some_comes_to_all_honest_members_or_none() {
    let block = block(50);
    let messages = coded(V, &block, false).remove(0);
    let voters: Vec<u32> = (0..SHARDS).map(|place| owner(place, LEADER)).collect();
    let bad = voters[5];
    let honest = &voters[..5];
    let (mut all, mut none) = (0, 0);
    for given in (0..1u32 << 5).filter(|set| set.count_ones() == 2) {
        for shown in 0..1u32 << 5 {
            for answered in [None, Some(0), Some(4)] {
                let mut nodes: Vec<_> = honest.iter().map(|seat| voter(*seat)).collect();
                let mut whole = [false; 5];
                let start = Instant::now();
                // (from, to, message)
                let mut queue: VecDeque<(u32, usize, Message)> = VecDeque::new();
                for at in 0..5 {
                    if given & (1 << at) != 0 {
                        queue.push_back((LEADER, at, Arc::clone(&messages[at])));
                    }
                    if shown & (1 << at) != 0 {
                        queue.push_back((bad, at, Arc::clone(&messages[5])));
                    }
                }
                let mut leader_gave = Given::default();
                for step in 0..=ROUNDS * SHARDS as u32 {
                    let now = start + ASK_AFTER * step;
                    while let Some((from, to, message)) = queue.pop_front() {
                        let Ok(taken) = nodes[to].take(from, &message, V, now) else {
                            continue;
                        };
                        let rebuilt = nodes[to].rebuild(&taken.root, taken.frame).unwrap();
                        whole[to] |= rebuilt.block.is_some();
                        let own = taken.pass_on.then_some(message);
                        for message in own.into_iter().chain(rebuilt.own) {
                            for other in (0..5).filter(|other| *other != to) {
                                queue.push_back((honest[to], other, Arc::clone(&message)));
                            }
                        }
                    }
                    for asker in 0..5 {
                        for (seat, request) in nodes[asker].asks(V, now) {
                            let answers = if seat == LEADER {
                                let held = messages.each_ref().map(|m| Some(Arc::clone(m)));
                                let seat = honest[asker];
                                match answered == Some(asker) {
                                    true => give(&held, &mut leader_gave, seat, &request),
                                    false => Vec::new(),
                                }
                            } else if let Some(at) = honest.iter().position(|of| *of == seat) {
                                nodes[at].answer(honest[asker], &request)
                            } else {
                                Vec::new()
                            };
                            queue.extend(answers.into_iter().map(|m| (seat, asker, m)));
                        }
                    }
                }
                assert!(
                    whole.iter().all(|w| *w == whole[0]),
                    "{given:b} {shown:b} {answered:?} {whole:?}"
                );
                *if whole[0] { &mut all } else { &mut none } += 1;
            }
        }
    }
    // The case covers both ends.
    assert!(all > 0 && none > 0, "all {all}, none {none}");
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
