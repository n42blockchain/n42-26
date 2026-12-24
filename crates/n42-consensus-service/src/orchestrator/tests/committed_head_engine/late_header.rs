//! The highest known commit has no header here and an older commit moves the marker: the
//! known one stays known and asked for, after a restart if it is on disk, and is compared
//! as soon as its header is here.

use super::evidence::{Member, VIEW, commit_votes, lead, marker_on_disk, vote_for};
use super::restored_lock::{ErrorLines, start_on, start_with, wrongly_signed};
use super::*;
use crate::committed_head_resolver::{DIVERGENCE_FLAG_FILE, DivergenceFlag};

/// What happens around the known commit of view 62, besides the older one of view 61.
const CASES: [&str; 4] = [
    "nothing",
    // A certificate of a higher view is the lock.
    "higher lock",
    // A commit of a higher view comes, also without a header.
    "higher commit",
    // The next commit of the older one's chain comes.
    "next commit",
];

/// Block 45 is the committed head; block 47 is known committed in view 62 without its
/// header, by a Decide or an offer; then block 46 is in view 61: the main chain's or, for
/// a fork, a sibling. One that is not on disk at a restart comes again after it.
#[tokio::test]
async fn a_known_commit_without_its_header_is_compared_when_it_comes() {
    let mut wrong = Vec::new();
    for case in CASES {
        for (fork, road) in [false, true]
            .iter()
            .flat_map(|fork| ["Decide", "offer"].map(|road| (*fork, road)))
        {
            for restart in [false, true] {
                let at = format!("{case}, fork {fork}, {road}, restart {restart}");
                let mut check = |what: &str, held: bool| {
                    if !held {
                        wrong.push(format!("{at}: {what}"));
                    }
                };
                let (store, main, _) = chain_with_a_fork();
                let older = if fork {
                    put(&store, main[45], 46, 9)
                } else {
                    main[46]
                };
                let mut own = vec![older];
                for number in 47..=50 {
                    own.push(if fork {
                        put(&store, own[own.len() - 1], number, 9)
                    } else {
                        main[number as usize]
                    });
                }
                let dir = tempfile::tempdir().unwrap();
                let links = || links_of(&store);
                let mut member = Member::new(start_on(dir.path(), 59, links), main[44]);
                member.orch.engine.on_timeout().unwrap();
                commit(&mut member.orch.engine, 60, main[45]);
                member.deliver().await;

                let known = main[47];
                let raw = store.lock().unwrap().remove(&known).unwrap();
                let engine = &mut member.orch.engine;
                if case == "higher lock" {
                    let lock = qc(engine, 80, main[45], false);
                    engine.adopt_verified_qc(&lock).unwrap();
                }
                let kqc = qc(engine, 62, known, true);
                if road == "offer" {
                    engine.offer_commit(&kqc);
                } else {
                    commit(engine, 62, known);
                }
                engine.offer_commit(&qc(engine, 61, older, true));
                assert_eq!(marker_on_disk(dir.path()), older, "{at}");
                // The next one's way down is here and the known one is not on it.
                let early = fork && case == "next commit";
                let mut higher = None;
                match case {
                    "higher commit" => {
                        higher = store.lock().unwrap().remove(&own[4]);
                        engine.offer_commit(&qc(engine, 65, own[4], true));
                        engine.enter_known_commit().unwrap();
                    }
                    "next commit" => {
                        commit(engine, 63, own[2]);
                        assert_eq!(marker_on_disk(dir.path()), older, "{at}");
                    }
                    _ => {}
                }
                member.deliver().await;
                // The lock on disk is one certificate: a higher one takes its place.
                let on_disk = lock_on_disk(dir.path()) == Some((62, known));
                let stays = early || ["nothing", "higher lock"].contains(&case);
                assert_eq!(on_disk, stays, "{at}");
                let again = restart && !on_disk;

                if restart {
                    let head = member.orch.head_block_hash;
                    let view = member.orch.engine.current_view();
                    drop(member);
                    member = Member::new(start_on(dir.path(), view, links), head);
                    member.orch.enter_start_view();
                }
                let engine = &member.orch.engine;
                let asked = (0..16).any(|_| {
                    let link = engine.committed_head_missing_link();
                    link.is_some_and(|(block, _)| block == known)
                });
                check("asked for", asked || again || early);
                check("halt before", engine.committed_head_diverged() == early);
                let marker = marker_on_disk(dir.path());
                check("marker", marker == older || again);

                store.lock().unwrap().insert(known, raw);
                if let Some(higher) = higher {
                    // The own chain is whole again: only the known one can part from it.
                    store.lock().unwrap().insert(own[4], higher);
                }
                // The start takes the lock's commit, its header being here.
                let head = if early || restart && case == "next commit" {
                    own[2]
                } else {
                    marker
                };
                let ((), lines) = ErrorLines::count(&head.to_string(), || {
                    if again {
                        member.orch.engine.offer_commit(&kqc);
                    }
                    member.orch.engine.block_on_committed_chain(known);
                });
                let engine = &mut member.orch.engine;
                engine.enter_known_commit().unwrap();
                check("halt", engine.committed_head_diverged() == fork);
                let flag = std::fs::read(dir.path().join(DIVERGENCE_FLAG_FILE)).ok();
                check("flag", flag.is_some() == fork);
                if let Some(flag) = flag {
                    let flag: DivergenceFlag = serde_json::from_slice(&flag).unwrap();
                    let sides = [flag.head, flag.commit];
                    check("both sides", sides.contains(&known));
                    check("the marker's side", sides.contains(&head));
                    check("the line names it", early || lines > 0);
                    check(
                        "marker not taken back",
                        marker_on_disk(dir.path()) == marker,
                    );
                    let signed = vote_for(&mut member.orch, own[4], own[3]);
                    check("no vote", signed.is_empty());
                } else if !fork {
                    let top = match case {
                        "higher commit" => 65,
                        "next commit" => 63,
                        _ => 62,
                    };
                    let resolver = engine.committed_head_resolver();
                    check("the marker goes on", resolver.committed_view() == Some(top));
                    if top != 65 {
                        let signed = vote_for(&mut member.orch, main[50], main[49]);
                        check("votes go on", signed.len() == 1);
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A proposal on the marker's block that does not lead through the known commit gets no
/// vote: also not after a restart that finds the known one on disk, the marker's own
/// header here or not.
#[tokio::test]
async fn no_vote_beside_the_known_commit() {
    let mut wrong = Vec::new();
    for road in ["late Decide", "offer", "Decide", "Timeout QC"] {
        for restart in ["no", "yes", "marker without header"] {
            let (store, main, _) = chain_with_a_fork();
            let side = put(&store, main[45], 46, 9);
            let known = put(&store, side, 47, 9);
            let dir = tempfile::tempdir().unwrap();
            let links = || links_of(&store);
            let mut member = Member::new(start_on(dir.path(), 59, links), main[44]);
            member.orch.engine.on_timeout().unwrap();
            commit(&mut member.orch.engine, 60, main[45]);
            member.deliver().await;
            store.lock().unwrap().remove(&known);
            let engine = &mut member.orch.engine;
            let kqc = qc(engine, VIEW, known, true);
            if road != "Decide" {
                let lock = qc(engine, 80, main[45], false);
                engine.adopt_verified_qc(&lock).unwrap();
            }
            match road {
                "offer" => engine.offer_commit(&kqc),
                "Timeout QC" => {
                    engine.adopt_verified_qc(&kqc).unwrap();
                }
                _ => commit(engine, VIEW, known),
            }
            assert_eq!(lock_on_disk(dir.path()), Some((VIEW, known)), "{road}");
            engine.offer_commit(&qc(engine, 62, main[46], true));
            assert_eq!(marker_on_disk(dir.path()), main[46], "{road}");
            let view = engine.current_view();
            if restart != "no" {
                drop(member);
                if restart != "yes" {
                    store.lock().unwrap().remove(&main[46]);
                }
                member = Member::new(start_on(dir.path(), view, links), main[45]);
                member.orch.enter_start_view();
            }
            let mut votes = vote_for(&mut member.orch, main[47], main[46]);
            import(&mut member.orch.engine, main[47], main[46]);
            votes.extend(round1_votes(&mut member.orch.output_rx));
            let resolver = member.orch.engine.committed_head_resolver();
            if !votes.is_empty() || resolver.known_commit() != Some(kqc) {
                wrong.push(format!("{road}, restart {restart}: {votes:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The marker is at view 60, a commit of view 66 and one of view 70 are known; the
/// headers of the first and between the two are missing. Votes wait until both are here,
/// and both are asked for; the first that comes may show the fork, running or started
/// again from the snapshot with the first commit and the lock with the second.
#[tokio::test]
async fn a_gap_below_the_newer_commit_is_decided_by_whatever_header_comes_first() {
    let mut wrong = Vec::new();
    for restart in [false, true] {
        for (fork, own_first) in [(false, false), (false, true), (true, false), (true, true)] {
            let at = format!("restart {restart}, fork {fork}, own header first {own_first}");
            let mut check = |what: &str, held: bool| {
                if !held {
                    wrong.push(format!("{at}: {what}"));
                }
            };
            let (store, main, _) = chain_with_a_fork();
            let known = if fork {
                put(&store, main[45], 46, 9)
            } else {
                main[46]
            };
            let dir = tempfile::tempdir().unwrap();
            let links = || links_of(&store);
            let (mut orch, mut lanes) = start_on(dir.path(), 59, links);
            orch.engine.on_timeout().unwrap();
            commit(&mut orch.engine, 60, main[45]);
            let take = |hash| (hash, store.lock().unwrap().remove(&hash).unwrap());
            let (own, gap) = (take(known), take(main[47]));
            let kqc = qc(&orch.engine, 66, known, true);
            commit(&mut orch.engine, 66, known);
            commit(&mut orch.engine, 70, main[48]);
            if restart {
                let view = orch.engine.current_view();
                drop((orch, lanes));
                (orch, lanes) = start_with(dir.path(), view, kqc, links);
            }
            let mut member = Member::new((orch, lanes), main[44]);
            member.orch.enter_start_view();
            check(
                "waits",
                vote_for(&mut member.orch, main[49], main[48]).is_empty(),
            );
            for block in [known, main[47]] {
                let engine = &member.orch.engine;
                let asked = (0..16).any(|_| {
                    let link = engine.committed_head_missing_link();
                    link.is_some_and(|(at, _)| at == block)
                });
                check("both asked for", asked);
            }
            check("marker", marker_on_disk(dir.path()) == main[45]);
            check("no halt yet", !member.orch.engine.committed_head_diverged());

            let (first, second) = if own_first { (own, gap) } else { (gap, own) };
            store.lock().unwrap().insert(first.0, first.1);
            member.orch.engine.enter_known_commit().unwrap();
            let halted = member.orch.engine.committed_head_diverged();
            check("the gap decides", halted == (fork && !own_first));
            let signed = vote_for(&mut member.orch, main[49], main[48]);
            check("waits for the other", signed.is_empty());
            store.lock().unwrap().insert(second.0, second.1);
            member.orch.engine.enter_known_commit().unwrap();
            let halted = member.orch.engine.committed_head_diverged();
            check("both here", halted == fork);
            let signed = vote_for(&mut member.orch, main[50], main[49]);
            check("the vote", signed.is_empty() == fork);
            let sides = [known, main[45], main[46]];
            check(
                "marker not on the other chain",
                !fork || sides.contains(&marker_on_disk(dir.path())),
            );
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The marker is at view 60; the snapshot has the commit of view 66 and the lock the one
/// of view 70, whose header is here. On its chain the first one holds nothing once its own
/// header is here; on another chain the member halts; one that does not verify holds
/// nothing.
#[tokio::test]
async fn a_start_compares_the_lower_commit_first() {
    for (case, late) in [
        ("beside", true),
        ("on the chain", true),
        ("on the chain", false),
        ("not verified", true),
    ] {
        let at = format!("{case}, late {late}");
        let (store, main, _) = chain_with_a_fork();
        let known = if case == "on the chain" {
            main[47]
        } else {
            put(&store, main[45], 46, 9)
        };
        let dir = tempfile::tempdir().unwrap();
        let links = || links_of(&store);
        let (mut orch, lanes) = start_on(dir.path(), 59, links);
        orch.engine.on_timeout().unwrap();
        commit(&mut orch.engine, 60, main[45]);
        let raw = store.lock().unwrap().remove(&known).unwrap();
        let top = store.lock().unwrap().remove(&main[48]).unwrap();
        let kqc = if case == "not verified" {
            wrongly_signed(&orch.engine, 66, known)
        } else {
            commit(&mut orch.engine, 66, known);
            qc(&orch.engine, 66, known, true)
        };
        commit(&mut orch.engine, 70, main[48]);
        assert_eq!(lock_on_disk(dir.path()), Some((70, main[48])), "{at}");
        assert_eq!(marker_on_disk(dir.path()), main[45], "{at}");
        let view = orch.engine.current_view();
        drop((orch, lanes));

        store.lock().unwrap().insert(main[48], top);
        if !late {
            store.lock().unwrap().insert(known, raw.clone());
        }
        let started = start_with(dir.path(), view, kqc, links);
        let mut member = Member::new(started, main[44]);
        let resolver = member.orch.engine.committed_head_resolver();
        let holds = late && case != "not verified";
        if case != "beside" {
            let c = resolver.committed_view();
            assert_eq!(c, Some(if holds { 60 } else { 70 }), "{at}");
        }
        member.orch.enter_start_view();
        let signed = vote_for(&mut member.orch, main[49], main[48]);
        assert_eq!(signed.is_empty(), holds, "{at}");
        let halted = member.orch.engine.committed_head_diverged();
        assert_eq!(halted, case == "beside", "{at}");
        // The marker follows once every source below the committed head is compared.
        let follows = !holds && !halted;
        let marker = if follows { main[48] } else { main[45] };
        assert_eq!(marker_on_disk(dir.path()), marker, "{at}");
        if holds && case != "beside" {
            store.lock().unwrap().insert(known, raw);
            member.orch.engine.enter_known_commit().unwrap();
            assert_eq!(vote_for(&mut member.orch, main[50], main[49]).len(), 1);
        }
    }
}

/// The marker's own header is missing and the lock is a later commit whose header is
/// here. A Decide for a higher one and a second restart leave the marker where it is: no
/// vote on the other side, and the halt with its header or before.
#[tokio::test]
async fn an_unplaced_marker_outlives_a_later_decide_and_a_restart() {
    for fork in [false, true] {
        let (store, main, _) = chain_with_a_fork();
        let old = if fork {
            put(&store, main[45], 46, 9)
        } else {
            main[46]
        };
        let dir = tempfile::tempdir().unwrap();
        let links = || links_of(&store);
        let (mut orch, mut lanes) = start_on(dir.path(), 59, links);
        orch.engine.on_timeout().unwrap();
        commit(&mut orch.engine, 60, old);
        assert_eq!(marker_on_disk(dir.path()), old);
        let raw = store.lock().unwrap().remove(&old).unwrap();
        // The headers do not lead down to genesis: only the marker's own decides.
        store.lock().unwrap().remove(&main[40]).unwrap();
        for (view, number) in [(66, 47), (70, 48)] {
            commit(&mut orch.engine, view, main[number]);
            let marker = marker_on_disk(dir.path());
            assert!(marker == old || !fork, "{view}");
            let view = orch.engine.current_view();
            drop((orch, lanes));
            (orch, lanes) = start_on(dir.path(), view, links);
        }
        let mut member = Member::new((orch, lanes), main[44]);
        member.orch.enter_start_view();
        let signed = vote_for(&mut member.orch, main[49], main[48]);
        assert_eq!(signed.is_empty(), fork, "{fork}");
        assert!(!fork || marker_on_disk(dir.path()) == old);
        store.lock().unwrap().insert(old, raw);
        member.orch.engine.enter_known_commit().unwrap();
        assert_eq!(member.orch.engine.committed_head_diverged(), fork);
        let signed = vote_for(&mut member.orch, main[50], main[49]);
        assert_eq!(signed.is_empty(), fork, "{fork}");
    }
}

/// A waiting commit comes again with its header after a restart: the member halts, also when
/// the files that held it are gone and it has voted for the other chain since.
#[tokio::test]
async fn a_commit_that_comes_again_after_a_restart_halts() {
    for voted in [false, true] {
        let (store, main, _) = chain_with_a_fork();
        let side = put(&store, main[45], 46, 9);
        let known = put(&store, side, 47, 9);
        let dir = tempfile::tempdir().unwrap();
        let links = || links_of(&store);
        let (mut orch, lanes) = start_on(dir.path(), 59, links);
        orch.engine.on_timeout().unwrap();
        commit(&mut orch.engine, 60, main[45]);
        let raw = store.lock().unwrap().remove(&known).unwrap();
        let kqc = qc(&orch.engine, VIEW, known, true);
        orch.engine.offer_commit(&kqc);
        orch.engine
            .offer_commit(&qc(&orch.engine, 62, main[46], true));
        assert_eq!(marker_on_disk(dir.path()), main[46]);
        let view = orch.engine.current_view();
        drop((orch, lanes));

        if voted {
            // The files from before the commit: the member does not know it any more.
            std::fs::remove_file(dir.path().join("locked_qc.bin")).unwrap();
            std::fs::remove_file(dir.path().join("waiting_commits.bin")).unwrap();
        }
        let mut member = Member::new(start_on(dir.path(), view, links), main[45]);
        member.orch.enter_start_view();
        if voted {
            let signed = vote_for(&mut member.orch, main[47], main[46]);
            assert_eq!(signed.len(), 1);
        }
        store.lock().unwrap().insert(known, raw);
        member.orch.engine.offer_commit(&kqc);
        assert!(member.orch.engine.committed_head_diverged(), "{voted}");
        assert!(dir.path().join(DIVERGENCE_FLAG_FILE).exists());
        assert!(vote_for(&mut member.orch, main[48], main[47]).is_empty());
    }
}

/// Stopped after a commit's header placed it and before its block came: the start has
/// the marker above the execution head. The member goes on, asks for the block, and
/// neither the head nor a vote for a child goes before the block is here.
#[tokio::test]
async fn a_start_with_the_marker_above_the_head_waits_for_the_block() {
    for road in ["Decide", "own CommitQC"] {
        let (store, main, _) = chain_with_a_fork();
        let dir = tempfile::tempdir().unwrap();
        let made_in = if road == "Decide" { 64 } else { 65 };
        let (block, rlp) = test_gov5_block_rlp(main[45], 46, made_in);
        let (child, child_rlp) = test_gov5_block_rlp(block, 47, made_in + 1);
        let mut fields = &rlp[..];
        alloy_rlp::Header::decode(&mut fields).unwrap();
        let mut rest = fields;
        let header = alloy_rlp::Header::decode(&mut rest).unwrap();
        let end = fields.len() - rest.len() + header.payload_length;
        // Headers of this test, and those of the bodies that came over the wire.
        let links = || {
            let store = Arc::clone(&store);
            HashBoundLinks::new(move |hash: &B256| {
                let own = store.lock().unwrap().get(hash).cloned();
                own.or_else(|| n42_consensus::gov5_native_header_rlp(hash))
            })
        };
        let mut member = Member::new(start_on(dir.path(), 59, links), main[45]);
        member.orch.engine.on_timeout().unwrap();
        commit(&mut member.orch.engine, 60, main[45]);
        member.deliver().await;
        let header = Arc::from(&fields[..end]);
        store.lock().unwrap().insert(block, header);
        if road == "Decide" {
            commit(&mut member.orch.engine, VIEW, block);
        } else {
            lead(&mut member.orch.engine, block, main[45], main[45]);
            commit_votes(&mut member.orch.engine, block);
        }
        let mut told = 0;
        while let Ok(output) = member.orch.output_rx.try_recv() {
            if let EngineOutput::BlockCommitted {
                view, commit_qc, ..
            } = output
            {
                let service = &mut member.orch;
                service
                    .handle_block_committed(view, block, commit_qc, None)
                    .await;
                told += 1;
            }
        }
        assert_eq!(told, 1, "{road}");
        assert_eq!(marker_on_disk(dir.path()), block, "{road}");
        assert_eq!(lock_on_disk(dir.path()), Some((VIEW, block)), "{road}");
        assert_eq!(member.orch.head_block_hash, main[45], "{road}");
        assert!(!member.el.fcu_heads().contains(&block), "{road}");
        let view = member.orch.engine.current_view();
        drop(member);
        store.lock().unwrap().remove(&block);

        let mut member = Member::new(start_on(dir.path(), view, links), main[45]);
        member.orch.head_block_number = 45;
        member.orch.enter_start_view();
        assert!(!member.orch.engine.committed_head_diverged());
        let source = n42_network::PeerId::random();
        let orch = &mut member.orch;
        orch.handle_network_event(NetworkEvent::PeerConnected(source))
            .await;
        assert!(asked(&mut member.lanes.1).contains(&block), "{road}");

        // A child is proposed, and its body comes before the block's.
        let mut next = orch.engine.current_view();
        next += u64::from(next % u64::from(N) == u64::from(ME));
        let justify = qc(&orch.engine, next - 1, block, false);
        orch.engine.adopt_verified_qc(&justify).unwrap();
        let message = proposal(&orch.engine, next, child, justify);
        orch.engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Proposal(message)))
            .unwrap();
        orch.remember_h2_v4_block_view(child, next);
        orch.handle_h2_v4_gov5_block(source, child_rlp, None).await;
        orch.engine.recheck_committed_head().unwrap();
        orch.drive_async_commits().await;
        assert!(round1_votes(&mut orch.output_rx).is_empty(), "{road}");
        assert_eq!(orch.head_block_hash, main[45], "{road}");
        assert!(member.el.fcu_heads().is_empty(), "{road}");

        orch.handle_network_event(NetworkEvent::Gov5BlockFetched {
            source,
            requested_hash: block,
            rlp: rlp.into(),
        })
        .await;
        assert_eq!(orch.engine.committed_head_missing_link(), None, "{road}");
        assert_eq!(round1_votes(&mut orch.output_rx), vec![(next, child)]);
        assert_eq!(orch.head_block_hash, block, "{road}");
        commit(&mut orch.engine, next, child);
        member.deliver().await;
        assert_eq!(member.stands(dir.path()), [child; 6], "{road}");
    }
}

/// The header is here and the next look at the waiting ones is not due: the next commit
/// and the next head are carried out only after the comparison.
#[test]
fn a_commit_is_carried_out_after_the_known_one_is_placed() {
    for road in ["own CommitQC", "Decide", "head"] {
        let (store, main, _) = chain_with_a_fork();
        let older = put(&store, main[45], 46, 9);
        let next = put(&store, older, 47, 9);
        let dir = tempfile::tempdir().unwrap();
        let marker = Marker::Committed {
            hash: main[45],
            view: 60,
        };
        let resolver = MarkerResolver::new(marker, links_of(&store))
            .with_reseed(identity(), vset())
            .with_real_interval();
        let log = dir.path().join("vote_log.bin");
        let (mut engine, _rx) = engine_at(61, log, Arc::new(resolver));
        let raw = store.lock().unwrap().remove(&main[47]).unwrap();
        engine.offer_commit(&qc(&engine, 65, main[47], true));
        engine.offer_commit(&qc(&engine, 61, older, true));
        assert_eq!(marker_on_disk(dir.path()), older);
        if road == "own CommitQC" {
            lead(&mut engine, next, older, older);
        }
        // A look at the waiting ones, just now.
        engine.recheck_committed_head().unwrap();
        store.lock().unwrap().insert(main[47], raw);
        match road {
            "Decide" => commit(&mut engine, VIEW, next),
            "own CommitQC" => commit_votes(&mut engine, next),
            _ => assert!(!engine.block_on_committed_chain(next)),
        }
        assert_eq!(marker_on_disk(dir.path()), older, "{road}");
        assert!(engine.committed_head_diverged(), "{road}");
    }
}
