//! A verified commit is compared with the highest one known here too, also while the
//! header of that one is missing.

use super::evidence::{Member, VIEW, commit_votes, lead, marker_on_disk, vote_for};
use super::restored_lock::start_on;
use super::*;
use crate::committed_head_resolver::DIVERGENCE_FLAG_FILE;

const ROADS: [&str; 5] = [
    "Decide",
    "late Decide",
    "own CommitQC",
    "older CommitQC",
    "header",
];

/// Block 45 is the committed head and executed, the commit of block 46 is known, its
/// block not executed and with `here` its header stored. Then `road` brings a commit
/// of a sibling of block 46: marker and execution head stay, no child of the sibling
/// gets a vote, and the fork is on record once both headers are here.
#[tokio::test]
async fn a_commit_beside_the_highest_known_one_moves_no_head() {
    let mut wrong = Vec::new();
    for (road, here, votes) in ROADS
        .iter()
        .flat_map(|road| [true, false].map(|here| (*road, here)))
        .flat_map(|(road, here)| [true, false].map(|votes| (road, here, votes)))
    {
        {
            let (store, main, _) = chain_with_a_fork();
            let beside = put(&store, main[45], 46, 9);
            let child = put(&store, beside, 47, 9);
            let dir = tempfile::tempdir().unwrap();
            let (probe, _) = engine_at(1, dir.path().join("p.bin"), Arc::new(Unasked));
            let carried = wire(qc(&probe, VIEW, beside, true));
            let links = || Carrying {
                links: links_of(&store),
                qcs: HashMap::from([(child, carried.clone())]),
            };
            let mut member = Member::new(start_on(dir.path(), 59, links), main[44]);
            member.orch.engine.on_timeout().unwrap();
            commit(&mut member.orch.engine, 60, main[45]);
            member.deliver().await;
            assert_eq!(member.stands(dir.path()), [main[45]; 6]);
            if road == "own CommitQC" {
                lead(&mut member.orch.engine, beside, main[45], main[45]);
            }
            let raw = store.lock().unwrap().get(&main[46]).unwrap().clone();
            if !here {
                store.lock().unwrap().remove(&main[46]);
            }
            // Known, not executed.
            let known = qc(&member.orch.engine, 62, main[46], true);
            member.orch.engine.offer_commit(&known);
            let marker = if here { main[46] } else { main[45] };
            let engine = &mut member.orch.engine;
            assert_eq!(marker_on_disk(dir.path()), marker, "{road} {here}");
            match road {
                "Decide" => commit(engine, VIEW, beside),
                "late Decide" => {
                    let later = qc(engine, 80, main[45], false);
                    engine.adopt_verified_qc(&later).unwrap();
                    commit(engine, VIEW, beside);
                }
                "own CommitQC" => commit_votes(engine, beside),
                "older CommitQC" => engine.offer_commit(&qc(engine, 61, beside, true)),
                "header" => import(engine, child, beside),
                other => panic!("{other}"),
            }
            member.deliver().await;
            member.orch.engine.block_on_committed_chain(beside);
            member.orch.drive_async_commits().await;
            let mut check = |what: &str, held: bool| {
                if !held {
                    wrong.push(format!("{road}, header here {here}: {what}"));
                }
            };
            let flag = dir.path().join(DIVERGENCE_FLAG_FILE);
            // Without the known one's header: when the other is a commit of a later view
            // whose way down is here.
            check(
                "halt at once",
                flag.exists() == (here || road != "older CommitQC"),
            );
            // An older one is placed by its own headers: so is each block's in a catch-up.
            let older = road == "older CommitQC" && !here;
            check("marker", older || marker_on_disk(dir.path()) == marker);
            check("head", member.orch.head_block_hash == main[45]);
            check("forkchoice", !member.el.fcu_heads().contains(&beside));
            if votes {
                let signed = vote_for(&mut member.orch, child, beside);
                check("vote", signed.is_empty());
                continue;
            }

            store.lock().unwrap().insert(main[46], raw);
            import(&mut member.orch.engine, main[46], main[45]);
            member.orch.engine.block_on_committed_chain(beside);
            member.orch.drive_async_commits().await;
            check("halt with the header", flag.exists());
            check(
                "marker at the end",
                older || marker_on_disk(dir.path()) != beside,
            );
            check("head at the end", member.orch.head_block_hash == main[45]);
            check(
                "forkchoice at the end",
                !member.el.fcu_heads().contains(&beside),
            );
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A later CommitQC for a block above the committed head whose ancestor is beside it:
/// the block is not imported for want of its parent, its header is known all the same
/// and the parent is asked for. No vote goes to the other side meanwhile, and with the
/// parent's header the fork is on record.
#[tokio::test]
async fn the_header_of_a_block_that_is_not_imported_reaches_the_rule() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let source = n42_network::PeerId::random();
    let (parent, _) = test_gov5_block_rlp(main[45], 46, 61);
    let (middle, middle_rlp) = test_gov5_block_rlp(parent, 47, 61);
    let (child, child_rlp) = test_gov5_block_rlp(middle, 48, 61);
    // The process-wide registry behind the chain of this test.
    let links = || {
        let store = Arc::clone(&store);
        HashBoundLinks::new(move |hash: &B256| {
            let own = store.lock().unwrap().get(hash).cloned();
            own.or_else(|| n42_consensus::gov5_native_header_rlp(hash))
        })
    };
    let mut member = Member::new(start_on(dir.path(), 59, links), main[45]);
    let orch = &mut member.orch;
    orch.head_block_number = 45;
    orch.engine.on_timeout().unwrap();
    commit(&mut orch.engine, 60, main[45]);
    commit(&mut orch.engine, 62, main[46]);
    let later = qc(&orch.engine, 63, child, true);
    orch.engine.offer_commit(&later);
    assert!(n42_consensus::gov5_native_header_rlp(&child).is_none());

    orch.handle_h2_v4_gov5_block(source, child_rlp, None).await;
    assert!(n42_consensus::gov5_native_header_rlp(&child).is_some());
    orch.engine.block_on_committed_chain(child);
    assert!(!member.el.fcu_heads().contains(&child));
    let engine = &member.orch.engine;
    let asked = (0..16).any(|_| {
        let link = engine.committed_head_missing_link();
        link.is_some_and(|(block, _)| block == middle)
    });
    assert!(asked);
    assert!(!dir.path().join(DIVERGENCE_FLAG_FILE).exists());
    assert!(vote_for(&mut member.orch, main[47], main[46]).is_empty());

    let block = member
        .orch
        .handle_h2_v4_gov5_block(source, middle_rlp, None);
    block.await;
    member.orch.engine.block_on_committed_chain(middle);
    assert!(dir.path().join(DIVERGENCE_FLAG_FILE).exists());
    assert!(vote_for(&mut member.orch, main[48], main[47]).is_empty());
}

/// Commits 45 of view 60 and 46 of view 62 are parent and child: one of view 61 for another
/// block is the fork at once, without its header.
#[test]
fn a_commit_between_a_parents_and_its_childs_is_the_fork_at_once() {
    let (store, main, _) = chain_with_a_fork();
    let dir = tempfile::tempdir().unwrap();
    let (mut orch, _lanes) = start_on(dir.path(), 59, || links_of(&store));
    orch.engine.on_timeout().unwrap();
    commit(&mut orch.engine, 60, main[45]);
    commit(&mut orch.engine, 62, main[46]);
    let between = qc(&orch.engine, 61, B256::repeat_byte(0x71), true);
    orch.engine.offer_commit(&between);
    orch.engine.recheck_committed_head().unwrap();
    assert!(orch.engine.committed_head_diverged());
    assert!(dir.path().join(DIVERGENCE_FLAG_FILE).exists());
    assert!(vote_for(&mut orch, main[47], main[46]).is_empty());
}
