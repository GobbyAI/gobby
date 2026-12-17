use gobby_agents::spawn_resume_admission::{
    ResumeDefinition, ResumeLaunchDefaults, ResumeRefusal, ResumeTarget, admit_resume_target,
    resume_launch_defaults,
};
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(1);
const OTHER_PROJECT: Uuid = Uuid::from_u128(2);
const THREAD: &str = "provider-thread/opaque";

fn dormant_target() -> ResumeTarget<'static> {
    ResumeTarget {
        session_id: "persisted-session-id",
        project_id: PROJECT,
        provider: "codex",
        session_status: "completed",
        provider_thread: Some(THREAD),
        stored_definition: None,
        live_pane: false,
        linked_run_status: None,
    }
}

#[test]
fn admits_dormant_target_for_each_supported_native_provider() {
    for provider in ["agy", "claude", "codex", "droid", "grok"] {
        let target = ResumeTarget {
            provider,
            ..dormant_target()
        };
        assert_eq!(
            admit_resume_target(Some(PROJECT), Some(&target), Some(provider), None),
            Ok(THREAD)
        );
    }
    assert_eq!(
        admit_resume_target(Some(PROJECT), Some(&dormant_target()), Some(""), None),
        Ok(THREAD)
    );
}

#[test]
fn refuses_scope_and_provider_before_liveness_and_thread_checks() {
    use ResumeRefusal::*;

    assert_eq!(
        admit_resume_target(None, None, None, None),
        Err(MissingContext)
    );
    assert_eq!(
        admit_resume_target(Some(PROJECT), None, None, None),
        Err(MissingTarget)
    );

    let mut target = ResumeTarget {
        project_id: OTHER_PROJECT,
        provider: "unknown",
        session_status: "active",
        provider_thread: None,
        ..dormant_target()
    };
    assert_eq!(
        admit_resume_target(Some(PROJECT), Some(&target), Some("claude"), None),
        Err(WrongProject)
    );
    target.project_id = PROJECT;
    assert_eq!(
        admit_resume_target(Some(PROJECT), Some(&target), Some("claude"), None),
        Err(UnsupportedProvider)
    );
    target.provider = "codex";
    assert_eq!(
        admit_resume_target(Some(PROJECT), Some(&target), Some("claude"), None),
        Err(ProviderMismatch)
    );
}

#[test]
fn checks_pane_and_linked_run_for_each_turn_ended_status() {
    for status in ["paused", "idle", "waiting"] {
        let mut target = ResumeTarget {
            session_status: status,
            ..dormant_target()
        };
        assert_eq!(
            admit_resume_target(Some(PROJECT), Some(&target), None, None),
            Ok(THREAD)
        );
        target.linked_run_status = Some("completed");
        assert_eq!(
            admit_resume_target(Some(PROJECT), Some(&target), None, None),
            Ok(THREAD)
        );
        target.live_pane = true;
        assert_eq!(
            admit_resume_target(Some(PROJECT), Some(&target), None, None),
            Err(ResumeRefusal::SessionLive)
        );
        target.live_pane = false;
        target.linked_run_status = Some("queued");
        assert_eq!(
            admit_resume_target(Some(PROJECT), Some(&target), None, None),
            Err(ResumeRefusal::SessionLive)
        );
    }
}

#[test]
fn refuses_live_session_even_without_pane_or_linked_run() {
    for status in [
        "active",
        "interrupted",
        "awaiting_input",
        "awaiting_approval",
        "awaiting_handoff",
    ] {
        let target = ResumeTarget {
            session_status: status,
            ..dormant_target()
        };
        assert_eq!(
            admit_resume_target(Some(PROJECT), Some(&target), None, None),
            Err(ResumeRefusal::SessionLive)
        );
    }
}

#[test]
fn refuses_live_linked_run_before_deleted_and_deleted_before_missing_thread() {
    let mut target = ResumeTarget {
        session_status: "deleted",
        provider_thread: None,
        ..dormant_target()
    };
    for status in ["pending", "queued", "running"] {
        target.linked_run_status = Some(status);
        assert_eq!(
            admit_resume_target(Some(PROJECT), Some(&target), None, None),
            Err(ResumeRefusal::AgentRunLive)
        );
    }
    target.linked_run_status = Some("completed");
    assert_eq!(
        admit_resume_target(Some(PROJECT), Some(&target), None, None),
        Err(ResumeRefusal::Deleted)
    );
}

#[test]
fn refuses_missing_and_placeholder_threads_before_retype() {
    let mut target = ResumeTarget {
        stored_definition: Some("fixture-seat"),
        ..dormant_target()
    };
    for thread in [
        None,
        Some(""),
        Some("agent-placeholder"),
        Some(target.session_id),
    ] {
        target.provider_thread = thread;
        assert_eq!(
            admit_resume_target(Some(PROJECT), Some(&target), None, None),
            Err(ResumeRefusal::MissingProviderThread)
        );
    }
    target.provider = "claude";
    target.stored_definition = None;
    target.provider_thread = Some(target.session_id);
    assert_eq!(
        admit_resume_target(Some(PROJECT), Some(&target), None, None),
        Ok(target.session_id)
    );
}

#[test]
fn missing_or_empty_definition_uses_default() {
    for stored_definition in [None, Some(""), Some("default")] {
        let target = ResumeTarget {
            stored_definition,
            ..dormant_target()
        };
        assert_eq!(
            admit_resume_target(Some(PROJECT), Some(&target), None, None),
            Ok(THREAD)
        );
    }
}

#[test]
fn definition_change_requires_enabled_destination_with_permission() {
    let target = ResumeTarget {
        stored_definition: Some("fixture-seat"),
        ..dormant_target()
    };
    assert_eq!(
        admit_resume_target(Some(PROJECT), Some(&target), None, None),
        Err(ResumeRefusal::DefinitionMismatch)
    );
    for (name, enabled, accepts_retype, expected) in [
        ("fixture-seat", true, false, Ok(THREAD)),
        ("other-seat", true, true, Ok(THREAD)),
        (
            "other-seat",
            false,
            true,
            Err(ResumeRefusal::DefinitionMismatch),
        ),
        (
            "other-seat",
            true,
            false,
            Err(ResumeRefusal::DefinitionMismatch),
        ),
    ] {
        let destination = ResumeDefinition {
            name,
            enabled,
            accepts_retype,
        };
        assert_eq!(
            admit_resume_target(Some(PROJECT), Some(&target), None, Some(destination)),
            expected
        );
    }
}

#[test]
fn resume_launch_uses_seat_provider_and_requested_overrides() {
    assert_eq!(
        resume_launch_defaults(
            "grok",
            Some("saved-model"),
            Some("medium"),
            Some("\t requested-model \n"),
            Some(" high "),
        ),
        ResumeLaunchDefaults {
            provider: "grok",
            model: Some("requested-model"),
            reasoning_effort: Some(" high "),
        }
    );
}

#[test]
fn resume_launch_falls_back_for_missing_or_placeholder_model_and_empty_effort() {
    for requested_model in [
        None,
        Some(""),
        Some("\t \n"),
        Some("INHERIT"),
        Some("<model>"),
    ] {
        for requested_effort in [None, Some("")] {
            assert_eq!(
                resume_launch_defaults(
                    "codex",
                    Some(" saved-model "),
                    Some("medium"),
                    requested_model,
                    requested_effort,
                ),
                ResumeLaunchDefaults {
                    provider: "codex",
                    model: Some("saved-model"),
                    reasoning_effort: Some("medium"),
                }
            );
        }
    }
}

#[test]
fn resume_launch_normalizes_saved_model_and_preserves_raw_effort() {
    for saved_model in [None, Some("\t  "), Some("inherit"), Some("<model>")] {
        assert_eq!(
            resume_launch_defaults("claude", saved_model, None, None, None),
            ResumeLaunchDefaults {
                provider: "claude",
                model: None,
                reasoning_effort: None
            }
        );
        assert_eq!(
            resume_launch_defaults("claude", saved_model, Some(""), None, None),
            ResumeLaunchDefaults {
                provider: "claude",
                model: None,
                reasoning_effort: Some("")
            }
        );
        assert_eq!(
            resume_launch_defaults("claude", saved_model, Some("medium"), None, Some(" ")),
            ResumeLaunchDefaults {
                provider: "claude",
                model: None,
                reasoning_effort: Some(" ")
            }
        );
    }
}
