use gobby_agents::spawn_resume_context::{
    ResumeCheckout, ResumeContext, ResumePreviousRun, ResumeRequest, ResumeRoute,
    resolve_resume_context,
};
use serde_json::{Map, Value, json};

fn request<'a>() -> ResumeRequest<'a> {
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

fn previous<'a>() -> ResumePreviousRun<'a> {
    ResumePreviousRun {
        task_id: Some("task-prior"),
        task_actionable: true,
        worktree_id: Some("worktree-prior"),
        clone_id: None,
        resume_metadata: None,
    }
}

fn metadata(claim: Value) -> Map<String, Value> {
    Map::from_iter([("claim".into(), claim)])
}

fn saved<'a>(worktree_id: Option<&'a str>, clone_id: Option<&'a str>) -> ResumeCheckout<'a> {
    ResumeCheckout::Saved {
        worktree_id,
        clone_id,
    }
}

#[test]
fn explicit_task_wins_over_inherited_task() {
    let request = ResumeRequest {
        task_id: Some("task-explicit"),
        ..request()
    };
    let context = resolve_resume_context(&request, Some(&previous()));
    assert_eq!(context.task_id, Some("task-explicit"));
}

#[test]
fn implicit_task_inherits_actionable_previous_task() {
    let context = resolve_resume_context(&request(), Some(&previous()));
    assert_eq!(context.task_id, Some("task-prior"));
}

#[test]
fn empty_explicit_task_inherits_previous_task() {
    let request = ResumeRequest {
        task_id: Some(""),
        ..request()
    };
    let context = resolve_resume_context(&request, Some(&previous()));
    assert_eq!(context.task_id, Some("task-prior"));
}

#[test]
fn empty_explicit_task_without_inheritance_is_no_task() {
    let request = ResumeRequest {
        task_id: Some(""),
        ..request()
    };
    let stale = ResumePreviousRun {
        task_actionable: false,
        ..previous()
    };
    let observed = [
        resolve_resume_context(&request, None).task_id,
        resolve_resume_context(&request, Some(&stale)).task_id,
    ];
    assert_eq!(observed, [None, None]);
}

#[test]
fn previous_task_that_is_not_actionable_is_not_inherited() {
    let run = ResumePreviousRun {
        task_actionable: false,
        ..previous()
    };
    let context = resolve_resume_context(&request(), Some(&run));
    assert_eq!(context.task_id, None);
}

#[test]
fn empty_previous_task_is_not_inherited() {
    let run = ResumePreviousRun {
        task_id: Some(""),
        ..previous()
    };
    let context = resolve_resume_context(&request(), Some(&run));
    assert_eq!(context.task_id, None);
}

#[test]
fn missing_previous_run_keeps_request_and_offers_workspace_fallback() {
    let context = resolve_resume_context(&request(), None);
    assert_eq!(
        context,
        ResumeContext {
            task_id: None,
            claim: true,
            checkout: ResumeCheckout::WorkspaceFallback,
        }
    );
}

#[test]
fn claim_defaults_to_request_when_previous_run_recorded_no_preference() {
    let empty = Map::new();
    for resume_metadata in [None, Some(&empty)] {
        let run = ResumePreviousRun {
            resume_metadata,
            ..previous()
        };
        assert!(resolve_resume_context(&request(), Some(&run)).claim);
    }
}

#[test]
fn previous_no_claim_preference_is_preserved() {
    let recorded = metadata(json!(false));
    let run = ResumePreviousRun {
        resume_metadata: Some(&recorded),
        ..previous()
    };
    let context = resolve_resume_context(&request(), Some(&run));
    assert!(!context.claim);
}

#[test]
fn recorded_claim_follows_python_truthiness() {
    let cases = [
        (json!(null), false),
        (json!(0), false),
        (json!(""), false),
        (json!([]), false),
        (json!({}), false),
        (json!(true), true),
        (json!(1), true),
        (json!("yes"), true),
    ];
    let observed: Vec<(Value, bool)> = cases
        .iter()
        .map(|(value, _)| {
            let recorded = metadata(value.clone());
            let run = ResumePreviousRun {
                resume_metadata: Some(&recorded),
                ..previous()
            };
            let claim = resolve_resume_context(&request(), Some(&run)).claim;
            (value.clone(), claim)
        })
        .collect();
    assert_eq!(observed, cases.to_vec());
}

#[test]
fn request_without_claim_never_claims() {
    let recorded = metadata(json!(true));
    let run = ResumePreviousRun {
        resume_metadata: Some(&recorded),
        ..previous()
    };
    let request = ResumeRequest {
        claim: false,
        ..request()
    };
    assert!(!resolve_resume_context(&request, Some(&run)).claim);
}

#[test]
fn implicit_local_checkout_returns_saved_worktree() {
    let context = resolve_resume_context(&request(), Some(&previous()));
    assert_eq!(context.checkout, saved(Some("worktree-prior"), None));
}

#[test]
fn checkout_mode_none_returns_saved_clone() {
    let run = ResumePreviousRun {
        worktree_id: None,
        clone_id: Some("clone-prior"),
        ..previous()
    };
    let request = ResumeRequest {
        checkout_mode: Some("none"),
        ..request()
    };
    let context = resolve_resume_context(&request, Some(&run));
    assert_eq!(context.checkout, saved(None, Some("clone-prior")));
}

#[test]
fn saved_worktree_and_clone_are_both_returned() {
    let run = ResumePreviousRun {
        clone_id: Some("clone-prior"),
        ..previous()
    };
    let context = resolve_resume_context(&request(), Some(&run));
    assert_eq!(
        context.checkout,
        saved(Some("worktree-prior"), Some("clone-prior"))
    );
}

#[test]
fn previous_run_without_saved_checkout_offers_workspace_fallback() {
    for (worktree_id, clone_id) in [(None, None), (Some(""), Some(""))] {
        let run = ResumePreviousRun {
            worktree_id,
            clone_id,
            ..previous()
        };
        let context = resolve_resume_context(&request(), Some(&run));
        assert_eq!(context.checkout, ResumeCheckout::WorkspaceFallback);
    }
}

#[test]
fn explicit_project_path_names_the_checkout() {
    let request = ResumeRequest {
        project_path: Some("/project/explicit"),
        project_path_explicit: true,
        ..request()
    };
    let context = resolve_resume_context(&request, Some(&previous()));
    assert_eq!(context.checkout, ResumeCheckout::ExplicitProjectPath);
}

#[test]
fn implicit_or_empty_project_path_still_inherits_checkout() {
    for (project_path, project_path_explicit) in [
        (Some("/project/default"), false),
        (Some(""), true),
        (None, true),
    ] {
        let request = ResumeRequest {
            project_path,
            project_path_explicit,
            ..request()
        };
        let context = resolve_resume_context(&request, Some(&previous()));
        assert_eq!(context.checkout, saved(Some("worktree-prior"), None));
    }
}

#[test]
fn requested_checkout_is_unchanged() {
    let requests = [
        ResumeRequest {
            checkout_mode: Some("worktree"),
            ..request()
        },
        ResumeRequest {
            checkout_mode: Some(""),
            ..request()
        },
        ResumeRequest {
            worktree_id: Some("worktree-requested"),
            ..request()
        },
        ResumeRequest {
            clone_id: Some("clone-requested"),
            ..request()
        },
    ];
    for request in &requests {
        let context = resolve_resume_context(request, Some(&previous()));
        assert_eq!(context.checkout, ResumeCheckout::Unchanged);
    }
}

#[test]
fn empty_requested_checkout_ids_still_inherit() {
    let request = ResumeRequest {
        worktree_id: Some(""),
        clone_id: Some(""),
        ..request()
    };
    let context = resolve_resume_context(&request, Some(&previous()));
    assert_eq!(context.checkout, saved(Some("worktree-prior"), None));
}

#[test]
fn remote_route_inherits_task_and_claim_but_not_checkout() {
    let recorded = metadata(json!(false));
    let run = ResumePreviousRun {
        resume_metadata: Some(&recorded),
        ..previous()
    };
    let request = ResumeRequest {
        route: ResumeRoute::Remote,
        ..request()
    };
    assert_eq!(
        resolve_resume_context(&request, Some(&run)),
        ResumeContext {
            task_id: Some("task-prior"),
            claim: false,
            checkout: ResumeCheckout::Unchanged,
        }
    );
}
