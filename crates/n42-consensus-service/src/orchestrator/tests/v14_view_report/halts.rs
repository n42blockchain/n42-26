//! View reports and view certificates after a halt: none once two conflicting commits are proven,
//! before and after a restart. After a halt because this node's execution
//! refuses a committed block a report is allowed; the halted loop sends none.
//! The divergence flag of the committed head is tested in
//! `committed_head_engine.rs`.

use super::*;
use crate::halt::{Halt, HaltEvidence, HaltReason};
use n42_network::view_cert::ViewCertResponse;

fn conflicting_commit() -> HaltReason {
    HaltReason::ConflictingCommit {
        number: 7,
        committed: B256::repeat_byte(1),
        conflicting: B256::repeat_byte(2),
    }
}

fn refused_execution() -> HaltReason {
    HaltReason::CarriedFields {
        block: B256::repeat_byte(1),
        parent: B256::repeat_byte(2),
        field: "stateRoot".to_owned(),
        carried: serde_json::Value::Null,
        own: serde_json::Value::Null,
    }
}

fn member(halt: &Arc<Halt>) -> Node {
    let mut member = responder(1, 6, vote_qc(5));
    member.orch = member.orch.with_halt(halt.clone()).with_view_cert();
    member
}

/// The certificate this member serves to one in view 1.
fn serves_a_certificate(member: &mut Node) -> bool {
    matches!(
        member.orch.build_view_cert_response(1),
        ViewCertResponse::Cert(_)
    )
}

#[tokio::test]
async fn v14_1_no_view_report_after_two_conflicting_commits() {
    let nonce = B256::repeat_byte(0x5a);
    for (reason, may_answer) in [(conflicting_commit(), false), (refused_execution(), true)] {
        let dir = tempfile::tempdir().unwrap();
        let halt = Arc::new(Halt::open(dir.path()).unwrap());
        let mut running = member(&halt);
        assert!(
            answer(&mut running, PeerId::random(), nonce)
                .await
                .is_some()
        );
        assert!(serves_a_certificate(&mut running));
        halt.trip(HaltEvidence {
            reason,
            view: 5,
            commit_qc: None,
            at_unix_ms: 1,
        });
        // The restart reads the evidence from the data directory.
        let restarted = member(&Arc::new(Halt::open(dir.path()).unwrap()));
        for mut halted in [running, restarted] {
            assert!(halted.orch.halted());
            let body = answer(&mut halted, PeerId::random(), nonce).await;
            assert_eq!(body.is_some(), may_answer, "the responder itself");
            assert_eq!(serves_a_certificate(&mut halted), may_answer);

            // The halted loop drops the request.
            let Node {
                orch,
                mut commands,
                _outputs_tx: events,
                ..
            } = halted;
            events
                .send(NetworkEvent::ViewReportRequest {
                    peer: PeerId::random(),
                    request_id: 8,
                    nonce,
                })
                .await
                .unwrap();
            drop(events);
            tokio::time::timeout(Duration::from_secs(5), orch.run())
                .await
                .expect("the halted loop ends when its channels close");
            assert!(
                drain(&mut commands)
                    .iter()
                    .all(|command| !matches!(command, NetworkCommand::RespondViewReport { .. }))
            );
        }
    }
}
