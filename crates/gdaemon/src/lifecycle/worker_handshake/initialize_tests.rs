//! The initialize request body for each phase and its content steps, and the first phase's
//! `install_dir`. A child of `tests`, so it shares its helpers and the corpus reader.

use serde_json::{Value, json};

use super::{ScriptedChannel, response, session_at, unknown_outcome};
use crate::lifecycle::worker_handshake::{
    ContentSteps, INIT_PHASES, PhaseReply, WorkerCallError, initialize_body, perform_initialize,
};

/// The startup_content phase, the only phase whose body may carry members.
const CONTENT_PHASE: &str = "startup_content";

/// The compact bytes of the initialize body for `phase` with `steps`.
fn body_text(phase: &str, steps: ContentSteps) -> String {
    initialize_body(phase, steps).to_string()
}

/// A `ready` result for `phase` naming its successor, with `install_dir` added.
fn ready_with_install_dir(phase: &str, next_phase: Value, install_dir: Value) -> Value {
    json!({
        "phase": phase,
        "status": "ready",
        "next_phase": next_phase,
        "message": null,
        "error_type": null,
        "install_dir": install_dir,
    })
}

/// Runs one initialize for `phase` on a fresh session, answering `result` to operation 7:1.
async fn answer(phase: &str, result: Value) -> Result<PhaseReply, WorkerCallError> {
    let reply = json!({
        "protocol_version": 1,
        "generation": 7,
        "operation_id": "7:1",
        "result": result,
    });
    let mut channel = ScriptedChannel::replying([Ok(reply.to_string().into_bytes())]);
    perform_initialize(&mut channel, &mut session_at(7), phase, ContentSteps::ALL).await
}

#[test]
fn body_with_all_steps_is_exactly_phase() {
    for phase in INIT_PHASES {
        assert_eq!(
            body_text(phase, ContentSteps::ALL),
            format!(r#"{{"phase":"{phase}"}}"#),
            "{phase}: with every step on, the body is the phase alone"
        );
    }
}

#[test]
fn startup_content_body_carries_only_false_members() {
    let cases = [
        (
            ContentSteps {
                check_bundled_content: true,
                sync_bundled: false,
                import_landed: true,
            },
            r#"{"phase":"startup_content","sync_bundled":false}"#,
        ),
        (
            ContentSteps {
                check_bundled_content: true,
                sync_bundled: true,
                import_landed: false,
            },
            r#"{"phase":"startup_content","import_landed":false}"#,
        ),
        (
            ContentSteps {
                check_bundled_content: true,
                sync_bundled: false,
                import_landed: false,
            },
            r#"{"phase":"startup_content","sync_bundled":false,"import_landed":false}"#,
        ),
    ];
    for (steps, expected) in cases {
        assert_eq!(
            body_text(CONTENT_PHASE, steps),
            expected,
            "{steps:?}: the body carries each false member, in insertion order"
        );
    }
}

#[test]
fn members_never_appear_on_other_phases() {
    let off = ContentSteps {
        check_bundled_content: true,
        sync_bundled: false,
        import_landed: false,
    };
    for phase in INIT_PHASES
        .into_iter()
        .filter(|phase| *phase != CONTENT_PHASE)
    {
        assert_eq!(
            body_text(phase, off),
            format!(r#"{{"phase":"{phase}"}}"#),
            "{phase}: a phase other than startup_content never carries a member"
        );
    }
}

#[tokio::test]
async fn first_phase_reply_accepts_install_dir() {
    let result =
        ready_with_install_dir("storage_and_config", json!("content_refusal"), json!("/x"));
    let reply = answer("storage_and_config", result).await;
    assert_eq!(
        reply
            .as_ref()
            .ok()
            .and_then(|reply| reply.install_dir.as_deref()),
        Some("/x"),
        "a ready storage_and_config reply keeps its string install_dir: {reply:?}"
    );
}

#[tokio::test]
async fn install_dir_on_another_phase_is_unknown_outcome() {
    let result = ready_with_install_dir("content_refusal", json!("startup_content"), json!("/x"));
    let error = answer("content_refusal", result)
        .await
        .expect_err("install_dir is refused on any phase but the first");
    assert_eq!(unknown_outcome(error).command, "initialize");
}

#[tokio::test]
async fn install_dir_not_a_string_is_unknown_outcome() {
    let result = ready_with_install_dir("storage_and_config", json!("content_refusal"), json!(5));
    let error = answer("storage_and_config", result)
        .await
        .expect_err("a non-string install_dir is refused");
    assert_eq!(unknown_outcome(error).command, "initialize");
}

#[tokio::test]
async fn corpus_ready_with_next_phase_still_decodes() {
    let mut channel = ScriptedChannel::replying([Ok(response("ready with next phase"))]);
    let reply = perform_initialize(
        &mut channel,
        &mut session_at(7),
        "storage_and_config",
        ContentSteps::ALL,
    )
    .await
    .expect("the frozen first-phase vector decodes");
    assert_eq!(reply.next_phase.as_deref(), Some("content_refusal"));
    assert_eq!(
        reply.install_dir, None,
        "a reply without install_dir decodes with none"
    );
}
