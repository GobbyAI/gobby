use gobby_agents::spawn_resume_admission::{ResumeDefinition, ResumeLaunchDefaults, ResumeRefusal};
use gobby_agents::spawn_resume_context::{ResumeCheckout, ResumeRequest, ResumeRoute};
use gobby_agents::spawn_resume_facts::{
    ResumeSeatFacts, ResumeSeatPane, ResumeSeatRun, ResumeSeatTab, ResumeSeatWorkspace,
    ResumeTargetFacts,
};
use gobby_agents::spawn_resume_placement::{ResumePlacementPlan, ResumePlacementRefusal};
use gobby_agents::spawn_resume_plan::{
    ResumeAdmission, ResumeAdmissionRequest, admit_resume, resume_seat_context,
    resume_seat_placement,
};
use serde_json::{Value, json};
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(0x44000000000040008000000000000001);
const OTHER_PROJECT: Uuid = Uuid::from_u128(0x44000000000040008000000000000002);
const SESSION: Uuid = Uuid::from_u128(0x44000000000040008000000000000003);

fn target() -> ResumeTargetFacts {
    ResumeTargetFacts {
        session_id: SESSION,
        project_id: PROJECT,
        provider: "codex".into(),
        session_status: Some("paused".into()),
        provider_thread: "thread-1".into(),
        stored_definition: Some(json!("synthetic-seat")),
        live_pane: false,
        agent_run_id: None,
        linked_run_status: None,
        workspace_path: Some("/synthetic/seat".into()),
        model: Some("saved-model".into()),
        reasoning_effort: Some("low".into()),
    }
}

fn destination(name: &str, accepts_retype: bool) -> Option<ResumeDefinition<'_>> {
    Some(ResumeDefinition {
        name,
        enabled: true,
        accepts_retype,
    })
}

fn admission_request(name: &str) -> ResumeAdmissionRequest<'_> {
    ResumeAdmissionRequest {
        project_id: Some(PROJECT),
        provider: None,
        destination: destination(name, false),
        model: None,
        reasoning_effort: None,
    }
}

fn admitted<'a>(model: Option<&'a str>, effort: Option<&'a str>) -> ResumeAdmission<'a> {
    ResumeAdmission {
        provider_thread: "thread-1",
        defaults: ResumeLaunchDefaults {
            provider: "codex",
            model,
            reasoning_effort: effort,
        },
    }
}

fn request() -> ResumeRequest<'static> {
    ResumeRequest {
        route: ResumeRoute::Local,
        task_id: None,
        claim: true,
        checkout_mode: None,
        worktree_id: None,
        clone_id: None,
        project_path: None,
        project_path_explicit: false,
    }
}

fn run(id: &str, metadata: Value) -> ResumeSeatRun {
    ResumeSeatRun {
        id: id.into(),
        agent_name: Some("synthetic-seat".into()),
        metadata: Some(metadata),
    }
}

fn seat(metadata: Value) -> ResumeSeatFacts {
    ResumeSeatFacts {
        latest_run_id: Some("latest".into()),
        runs: vec![run("latest", metadata)],
        ..ResumeSeatFacts::default()
    }
}

fn workspace(tabs: Vec<ResumeSeatTab>, panes: Vec<ResumeSeatPane>) -> ResumeSeatWorkspace {
    ResumeSeatWorkspace {
        id: "workspace".into(),
        tabs,
        panes,
    }
}

fn tab(id: &str, title: Option<&str>) -> ResumeSeatTab {
    ResumeSeatTab {
        id: id.into(),
        title: title.map(Into::into),
    }
}

fn pane(id: &str, tab_id: &str, label: Option<&str>) -> ResumeSeatPane {
    ResumeSeatPane {
        id: id.into(),
        tab_id: tab_id.into(),
        label: label.map(Into::into),
    }
}

#[test]
fn admits_the_stored_seat_with_its_saved_launch_defaults() {
    let target = target();
    assert_eq!(
        admit_resume(Some(&target), &admission_request("synthetic-seat")),
        Ok(admitted(Some("saved-model"), Some("low")))
    );
    let request = ResumeAdmissionRequest {
        provider: Some("codex"),
        model: Some("asked-model"),
        reasoning_effort: Some("high"),
        ..admission_request("synthetic-seat")
    };
    assert_eq!(
        admit_resume(Some(&target), &request),
        Ok(admitted(Some("asked-model"), Some("high")))
    );
}

#[test]
fn refuses_missing_context_target_and_foreign_project_in_order() {
    let target = target();
    let no_project = ResumeAdmissionRequest {
        project_id: None,
        ..admission_request("synthetic-seat")
    };
    assert_eq!(
        admit_resume(None, &no_project),
        Err(ResumeRefusal::MissingContext)
    );
    assert_eq!(
        admit_resume(None, &admission_request("synthetic-seat")),
        Err(ResumeRefusal::MissingTarget)
    );
    let foreign = ResumeTargetFacts {
        project_id: OTHER_PROJECT,
        ..self::target()
    };
    assert_eq!(
        admit_resume(Some(&foreign), &admission_request("synthetic-seat")),
        Err(ResumeRefusal::WrongProject)
    );
    let mismatched = ResumeAdmissionRequest {
        provider: Some("claude"),
        ..admission_request("synthetic-seat")
    };
    assert_eq!(
        admit_resume(Some(&target), &mismatched),
        Err(ResumeRefusal::ProviderMismatch)
    );
}

#[test]
fn live_seat_and_linked_run_are_refused_from_stored_facts() {
    let live_pane = ResumeTargetFacts {
        live_pane: true,
        ..target()
    };
    assert_eq!(
        admit_resume(Some(&live_pane), &admission_request("synthetic-seat")),
        Err(ResumeRefusal::SessionLive)
    );
    let live_run = ResumeTargetFacts {
        session_status: Some("failed".into()),
        linked_run_status: Some("running".into()),
        ..target()
    };
    assert_eq!(
        admit_resume(Some(&live_run), &admission_request("synthetic-seat")),
        Err(ResumeRefusal::AgentRunLive)
    );
}

#[test]
fn missing_session_status_is_neither_live_nor_deleted() {
    let target = ResumeTargetFacts {
        session_status: None,
        ..target()
    };
    assert_eq!(
        admit_resume(Some(&target), &admission_request("synthetic-seat")),
        Ok(admitted(Some("saved-model"), Some("low")))
    );
}

#[test]
fn falsy_stored_definition_means_default() {
    for stored in [
        None,
        Some(json!(null)),
        Some(json!("")),
        Some(json!(false)),
        Some(json!(0)),
        Some(json!([])),
        Some(json!({})),
    ] {
        let target = ResumeTargetFacts {
            stored_definition: stored.clone(),
            ..target()
        };
        assert_eq!(
            admit_resume(Some(&target), &admission_request("default")),
            Ok(admitted(Some("saved-model"), Some("low"))),
            "{stored:?}"
        );
        assert_eq!(
            admit_resume(Some(&target), &admission_request("synthetic-seat")),
            Err(ResumeRefusal::DefinitionMismatch),
            "{stored:?}"
        );
    }
}

#[test]
fn truthy_non_string_stored_definition_matches_no_destination() {
    for stored in [
        json!(5),
        json!(true),
        json!(["synthetic-seat"]),
        json!({"a": 1}),
    ] {
        let target = ResumeTargetFacts {
            stored_definition: Some(stored.clone()),
            ..target()
        };
        for name in ["default", "synthetic-seat"] {
            assert_eq!(
                admit_resume(Some(&target), &admission_request(name)),
                Err(ResumeRefusal::DefinitionMismatch),
                "{stored:?} {name}"
            );
        }
        let no_destination = ResumeAdmissionRequest {
            destination: None,
            ..admission_request("default")
        };
        assert_eq!(
            admit_resume(Some(&target), &no_destination),
            Err(ResumeRefusal::DefinitionMismatch),
            "{stored:?}"
        );
        let retype = ResumeAdmissionRequest {
            destination: destination("synthetic-seat", true),
            ..admission_request("synthetic-seat")
        };
        assert_eq!(
            admit_resume(Some(&target), &retype),
            Ok(admitted(Some("saved-model"), Some("low"))),
            "{stored:?}"
        );
    }
}

#[test]
fn non_string_definition_refusal_follows_every_earlier_refusal() {
    let target = ResumeTargetFacts {
        stored_definition: Some(json!(5)),
        provider_thread: String::new(),
        ..target()
    };
    assert_eq!(
        admit_resume(Some(&target), &admission_request("synthetic-seat")),
        Err(ResumeRefusal::MissingProviderThread)
    );
    let live = ResumeTargetFacts {
        stored_definition: Some(json!(5)),
        session_status: Some("active".into()),
        ..self::target()
    };
    assert_eq!(
        admit_resume(Some(&live), &admission_request("synthetic-seat")),
        Err(ResumeRefusal::SessionLive)
    );
}

#[test]
fn context_inherits_task_claim_and_saved_checkout_from_the_latest_run() {
    let target = target();
    let seat = ResumeSeatFacts {
        task_id: Some("task-1".into()),
        task_actionable: true,
        worktree_id: Some("worktree-1".into()),
        ..seat(json!({"claim": false}))
    };
    let resolved = resume_seat_context(&target, &seat, &request());
    assert_eq!(resolved.context.task_id, Some("task-1"));
    assert!(!resolved.context.claim);
    assert_eq!(
        resolved.context.checkout,
        ResumeCheckout::Saved {
            worktree_id: Some("worktree-1"),
            clone_id: None,
        }
    );
    assert_eq!(resolved.workspace_path, None);
}

#[test]
fn context_skips_a_task_that_is_not_actionable() {
    let target = target();
    let seat = ResumeSeatFacts {
        task_id: Some("task-1".into()),
        task_actionable: false,
        ..seat(json!({}))
    };
    let resolved = resume_seat_context(&target, &seat, &request());
    assert_eq!(resolved.context.task_id, None);
    assert!(resolved.context.claim);
}

#[test]
fn workspace_fallback_returns_the_stored_path_for_the_caller_to_check() {
    let target = target();
    let seat = seat(json!({}));
    let resolved = resume_seat_context(&target, &seat, &request());
    assert_eq!(resolved.context.checkout, ResumeCheckout::WorkspaceFallback);
    assert_eq!(resolved.workspace_path, Some("/synthetic/seat"));

    let unrun = ResumeSeatFacts::default();
    let resolved = resume_seat_context(&target, &unrun, &request());
    assert_eq!(resolved.context.checkout, ResumeCheckout::WorkspaceFallback);
    assert_eq!(resolved.workspace_path, Some("/synthetic/seat"));
    assert!(resolved.context.claim);
}

#[test]
fn empty_or_missing_stored_path_gives_no_fallback_path() {
    for path in [None, Some(String::new())] {
        let target = ResumeTargetFacts {
            workspace_path: path.clone(),
            ..target()
        };
        let seat = seat(json!({}));
        let resolved = resume_seat_context(&target, &seat, &request());
        assert_eq!(resolved.context.checkout, ResumeCheckout::WorkspaceFallback);
        assert_eq!(resolved.workspace_path, None, "{path:?}");
    }
}

#[test]
fn no_fallback_path_when_the_request_or_route_settles_the_checkout() {
    let target = target();
    let seat = seat(json!({}));
    let explicit = ResumeRequest {
        project_path: Some("/explicit"),
        project_path_explicit: true,
        ..request()
    };
    let remote = ResumeRequest {
        route: ResumeRoute::Remote,
        ..request()
    };
    let own = ResumeRequest {
        checkout_mode: Some("worktree"),
        ..request()
    };
    for (request, checkout) in [
        (explicit, ResumeCheckout::ExplicitProjectPath),
        (remote, ResumeCheckout::Unchanged),
        (own, ResumeCheckout::Unchanged),
    ] {
        let resolved = resume_seat_context(&target, &seat, &request);
        assert_eq!(resolved.context.checkout, checkout);
        assert_eq!(resolved.workspace_path, None);
    }
}

#[test]
fn placement_splits_beside_the_latest_runs_own_pane() {
    let seat = ResumeSeatFacts {
        own_pane: Some(pane("own", "tab", None)),
        ..seat(json!({"placement": {"title": "Saved", "workspace_id": "workspace"}}))
    };
    assert_eq!(
        resume_seat_placement(&seat),
        Ok(ResumePlacementPlan {
            placement: Some(json!({"split": {"pane": "own", "axis": "down", "title": "Saved"}})),
            empty_tab_id: None,
        })
    );
}

#[test]
fn placement_follows_the_chain_to_the_recorded_workspace() {
    let seat = ResumeSeatFacts {
        latest_run_id: Some("latest".into()),
        runs: vec![
            run("latest", json!({"resume_previous_run_id": "earlier"})),
            run(
                "earlier",
                json!({"placement": {
                    "title": "Saved", "workspace_id": "workspace", "tab_id": "kept",
                    "beside_pane_id": "gone", "axis": "horizontal",
                }}),
            ),
        ],
        workspace: Some(workspace(
            vec![tab("kept", Some("Saved"))],
            vec![pane("neighbor", "kept", Some("n"))],
        )),
        ..ResumeSeatFacts::default()
    };
    assert_eq!(
        resume_seat_placement(&seat),
        Ok(ResumePlacementPlan {
            placement: Some(
                json!({"split": {"pane": "neighbor", "axis": "right", "title": "Saved"}})
            ),
            empty_tab_id: None,
        })
    );
}

#[test]
fn placement_reopens_a_recorded_empty_tab_by_its_id() {
    let seat = ResumeSeatFacts {
        workspace: Some(workspace(vec![tab("empty", None)], Vec::new())),
        ..seat(json!({"placement": {
            "title": "Saved", "workspace_id": "workspace", "tab_id": "empty",
        }}))
    };
    assert_eq!(
        resume_seat_placement(&seat),
        Ok(ResumePlacementPlan {
            placement: Some(json!({"tab": {"workspace": "workspace", "title": "Saved"}})),
            empty_tab_id: Some("empty"),
        })
    );
}

#[test]
fn placement_never_matches_an_untitled_tab_to_a_recorded_title() {
    let seat = ResumeSeatFacts {
        workspace: Some(workspace(
            vec![tab("untitled", None)],
            vec![pane("inside", "untitled", None)],
        )),
        ..seat(json!({"placement": {"kind": "tab", "title": "", "workspace_id": "workspace"}}))
    };
    assert_eq!(
        resume_seat_placement(&seat),
        Ok(ResumePlacementPlan {
            placement: Some(json!({"tab": {"workspace": "workspace", "title": ""}})),
            empty_tab_id: None,
        })
    );
}

#[test]
fn placement_refuses_a_recorded_placement_without_a_workspace() {
    let seat = seat(json!({"placement": {"title": "Saved"}}));
    assert_eq!(
        resume_seat_placement(&seat),
        Err(ResumePlacementRefusal::NoRecordedWorkspace)
    );
}

#[test]
fn placement_is_unplaced_without_a_latest_run() {
    assert_eq!(
        resume_seat_placement(&ResumeSeatFacts::default()),
        Ok(ResumePlacementPlan {
            placement: None,
            empty_tab_id: None,
        })
    );
}
