use std::collections::VecDeque;
use std::sync::Mutex;

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::{
    engine::driver::PassProject,
    event::{HookEvent, HookEventType, SessionSource},
};
use serde_json::json;
use time::OffsetDateTime;

use super::ready;
use crate::pipeline::{
    DispatchError,
    project::{
        ProjectCheckout, ProjectReads, ProjectResolution, ProjectSession, ProjectSource,
        resolve_project,
    },
};

const HUB: &str = "48340b8a-c3d3-4ede-9df0-024537a50cc6";
const NODE: &str = "b1a8642a-f9d6-4152-9b8e-a1dd37133cdc";
const A: &str = "e864723b-1bdb-4820-af54-e1df020381e0";
const B: &str = "85be0fbf-bf64-49fe-bf52-95ca7e79bfa1";

#[derive(Debug)]
enum Step {
    Session(String, Option<ProjectSession>),
    SessionFailure(String, DispatchError),
    Cached(Option<ProjectSession>),
    CachedFailure(DispatchError),
    Active(Option<ProjectSession>),
    ActiveFailure(DispatchError),
    Recover(Option<ProjectSession>),
    RecoverFailure(DispatchError),
    Checkout(String, Vec<ProjectCheckout>),
    Context(Option<String>),
    Local(Option<String>, Result<Option<String>, DispatchError>),
}

struct Reads(Mutex<VecDeque<Step>>);

impl Reads {
    fn new(steps: impl IntoIterator<Item = Step>) -> Self {
        Self(Mutex::new(steps.into_iter().collect()))
    }
    fn consume<T>(&self, check: impl FnOnce(&Step) -> T) -> T {
        let mut queue = self.0.lock().unwrap();
        let result = check(queue.front().expect("unexpected project lookup"));
        queue.pop_front();
        result
    }
    fn finished(&self) {
        assert!(
            self.0.lock().unwrap().is_empty(),
            "unconsumed project reads"
        );
    }
}

impl ProjectReads for Reads {
    fn by_session_id<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        Box::pin(async move {
            self.consume(|step| match step {
                Step::Session(expected, row) => {
                    assert_eq!(session_id, expected);
                    Ok(row.clone())
                }
                Step::SessionFailure(expected, error) => {
                    assert_eq!(session_id, expected);
                    Err(error.clone())
                }
                other => panic!("unexpected session read {other:?}"),
            })
        })
    }
    fn cached_session<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        Box::pin(async move {
            assert_eq!(event.session_id, "provider");
            assert_eq!(event.project_id, None);
            self.consume(|step| match step {
                Step::Cached(row) => Ok(row.clone()),
                Step::CachedFailure(error) => Err(error.clone()),
                other => panic!("unexpected cache read {other:?}"),
            })
        })
    }
    fn active_session<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        Box::pin(async move {
            assert_eq!(event.session_id, "provider");
            self.consume(|step| match step {
                Step::Active(row) => Ok(row.clone()),
                Step::ActiveFailure(error) => Err(error.clone()),
                other => panic!("unexpected active read {other:?}"),
            })
        })
    }
    fn recover_session<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        Box::pin(async move {
            assert_eq!(event.session_id, "provider");
            self.consume(|step| match step {
                Step::Recover(row) => Ok(row.clone()),
                Step::RecoverFailure(error) => Err(error.clone()),
                other => panic!("unexpected recovery {other:?}"),
            })
        })
    }
    fn checkouts<'a>(
        &'a self,
        machine_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<ProjectCheckout>, DispatchError>> {
        Box::pin(async move {
            Ok(self.consume(|step| match step {
                Step::Checkout(expected, rows) => {
                    assert_eq!(machine_id, expected);
                    rows.clone()
                }
                other => panic!("unexpected checkout read {other:?}"),
            }))
        })
    }
    fn current_context(&self) -> BoxFut<'_, Result<Option<String>, DispatchError>> {
        Box::pin(async {
            Ok(self.consume(|step| match step {
                Step::Context(project) => project.clone(),
                other => panic!("unexpected current-context read {other:?}"),
            }))
        })
    }
    fn local_project<'a>(
        &'a self,
        cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<String>, DispatchError>> {
        Box::pin(async move {
            self.consume(|step| match step {
                Step::Local(expected, result) => {
                    assert_eq!(cwd, expected.as_deref());
                    result.clone()
                }
                other => panic!("unexpected local project read {other:?}"),
            })
        })
    }
}

fn event(cwd: Option<&str>, machine: &str) -> HookEvent {
    HookEvent {
        event_type: HookEventType::BeforeTool,
        session_id: "provider".into(),
        source: SessionSource::Claude,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        cwd: cwd.map(str::to_owned),
        machine_id: Some(machine.into()),
        data: Default::default(),
        metadata: Default::default(),
        project_id: None,
        user_id: None,
        task_id: None,
        workflow_id: None,
        lifecycle: Default::default(),
    }
}

fn row(machine: &str, project: &str) -> ProjectSession {
    ProjectSession {
        machine_id: Some(machine.into()),
        project_id: Some(project.into()),
        cached_candidate: None,
    }
}

#[test]
fn project_resolution_forwards_a_candidate_only_from_a_scoped_cache_hit() {
    use crate::sessions::{
        lookup::BindingRow,
        preparation::{CachedProjectSession, SessionCandidate},
    };

    let candidate = SessionCandidate {
        row: BindingRow {
            id: "a31e5cf0-acbb-4272-9d2b-7bbbc6776698".into(),
            machine_id: Some(HUB.into()),
            project_id: A.into(),
            source: "claude".into(),
            external_id: "fixture".into(),
            session_type: "terminal".into(),
            terminal_context: None,
        },
        expected_run_id: None,
    };
    let mut local = row(HUB, A);
    local.cached_candidate = Some(candidate.clone());
    let foreign = ProjectSession {
        machine_id: Some(NODE.into()),
        ..local.clone()
    };

    let mut cached_event = event(Some("/work"), HUB);
    cached_event
        .metadata
        .insert("_project_cached_session".into(), json!(B));
    let cache = Reads::new([Step::Cached(Some(local.clone()))]);
    let cached = ready(resolve_project(
        &mut cached_event,
        EpochScope::Local,
        HUB,
        &cache,
    ))
    .unwrap();
    cache.finished();
    let mut expected = found(A, ProjectSource::ExistingSession);
    expected.cached_session = Some(CachedProjectSession {
        project_id: A.parse().unwrap(),
        candidate,
    });
    assert_eq!(cached, expected);

    let mut active_event = event(Some("/work"), HUB);
    let active = Reads::new([Step::Cached(Some(foreign)), Step::Active(Some(local))]);
    assert_eq!(
        ready(resolve_project(
            &mut active_event,
            EpochScope::Local,
            HUB,
            &active
        )),
        Ok(found(A, ProjectSource::ExistingSession)),
    );
    active.finished();
}

fn checkout(root: &str, project: &str) -> ProjectCheckout {
    ProjectCheckout {
        root_path: root.into(),
        project_id: project.into(),
    }
}

fn found(project: &str, source: ProjectSource) -> ProjectResolution {
    ProjectResolution {
        project: PassProject::Project(project.parse().unwrap()),
        source,
        cached_session: None,
    }
}

fn empty_lookups() -> [Step; 3] {
    [Step::Cached(None), Step::Active(None), Step::Recover(None)]
}

#[test]
fn site_row_6_project_from_node_checkout_rows() {
    let reads = Reads::new(empty_lookups().into_iter().chain([Step::Checkout(
        NODE.into(),
        vec![
            checkout("/work/repo", A),
            checkout("/work/repo/nested", B),
            checkout("/work/repo/nested-other", A),
        ],
    )]));
    let mut delivery = event(Some("/work/repo/nested/src"), NODE);
    delivery.project_id = Some(A.into());
    delivery.data.insert("project_id".into(), json!(A));
    let scope = EpochScope::Remote(NODE.parse().unwrap());
    assert_eq!(
        ready(resolve_project(&mut delivery, scope, HUB, &reads)),
        Ok(found(B, ProjectSource::Cwd))
    );
    assert_eq!(delivery.project_id.as_deref(), Some(B));
    assert_eq!(delivery.data["project_id"], json!(B));
    reads.finished();
}

#[test]
fn project_resolver_rejects_foreign_hints_and_accepts_owned_terminal_hint() {
    let reads = Reads::new([
        Step::Session("platform".into(), Some(row(HUB, A))),
        Step::Session("terminal".into(), Some(row(NODE, B))),
    ]);
    let mut delivery = event(Some("/unmatched"), NODE);
    delivery
        .metadata
        .insert("_platform_session_id".into(), json!("platform"));
    delivery.data.insert(
        "terminal_context".into(),
        json!({"gobby_session_id":"terminal"}),
    );
    assert_eq!(
        ready(resolve_project(
            &mut delivery,
            EpochScope::Remote(NODE.parse().unwrap()),
            HUB,
            &reads
        )),
        Ok(found(B, ProjectSource::TerminalContext))
    );
    reads.finished();
}

#[test]
fn project_remote_root_skips_without_local_fallback() {
    let reads = Reads::new(empty_lookups());
    let mut root = event(Some("/"), NODE);
    assert_eq!(
        ready(resolve_project(
            &mut root,
            EpochScope::Remote(NODE.parse().unwrap()),
            HUB,
            &reads
        )),
        Ok(ProjectResolution {
            project: PassProject::GlobalOnly,
            source: ProjectSource::Skipped,
            cached_session: None,
        })
    );
    reads.finished();
}

fn missing_checkout_reads() -> Reads {
    Reads::new(empty_lookups().into_iter().chain([Step::Checkout(
        NODE.into(),
        vec![checkout("/work/repository", A)],
    )]))
}

#[test]
fn project_missing_cwd_fails_without_local_fallback() {
    let reads = missing_checkout_reads();
    let mut delivery = event(None, NODE);
    assert_eq!(
        ready(resolve_project(
            &mut delivery,
            EpochScope::Remote(NODE.parse().unwrap()),
            HUB,
            &reads
        )),
        Err(DispatchError::NodeCheckoutUnavailable {
            machine_id: NODE.into()
        })
    );
    reads.finished();
}

#[test]
fn project_unmatched_checkout_fails_without_local_fallback() {
    let reads = missing_checkout_reads();
    let mut delivery = event(Some("/work/repository-other"), NODE);
    assert_eq!(
        ready(resolve_project(
            &mut delivery,
            EpochScope::Remote(NODE.parse().unwrap()),
            HUB,
            &reads
        )),
        Err(DispatchError::NodeCheckoutUnavailable {
            machine_id: NODE.into()
        })
    );
    reads.finished();
}

#[test]
fn project_local_explicit_precedence_and_global_only_use_real_scope() {
    let reads = Reads::new([]);
    let mut explicit = event(Some("/"), HUB);
    explicit.project_id = Some(A.into());
    explicit.data.insert("project_id".into(), json!(B));
    assert_eq!(
        ready(resolve_project(
            &mut explicit,
            EpochScope::Local,
            HUB,
            &reads
        )),
        Ok(found(A, ProjectSource::Explicit))
    );
    assert_eq!(explicit.data["project_id"], json!(A));
    reads.finished();
    let reads = Reads::new(
        empty_lookups()
            .into_iter()
            .chain([Step::Local(None, Ok(None))]),
    );
    let mut absent = event(None, HUB);
    assert_eq!(
        ready(resolve_project(&mut absent, EpochScope::Local, HUB, &reads)),
        Ok(ProjectResolution {
            project: PassProject::GlobalOnly,
            source: ProjectSource::Cwd,
            cached_session: None,
        })
    );
    reads.finished();
}

#[test]
fn project_local_root_uses_current_context() {
    let reads = Reads::new(
        empty_lookups()
            .into_iter()
            .chain([Step::Context(Some(B.into()))]),
    );
    let mut delivery = event(Some("/"), HUB);
    assert_eq!(
        ready(resolve_project(
            &mut delivery,
            EpochScope::Local,
            HUB,
            &reads
        )),
        Ok(found(B, ProjectSource::CurrentContext))
    );
    reads.finished();
}

#[test]
fn project_read_terminal_failures_born_passing() {
    let refusal = DispatchError::ProjectUnavailable {
        reason: "synthetic resolver refusal".into(),
    };
    let reads = Reads::new(
        empty_lookups()
            .into_iter()
            .chain([Step::Local(Some("/work".into()), Err(refusal.clone()))]),
    );
    let mut delivery = event(Some("/work"), HUB);
    assert_eq!(
        ready(resolve_project(
            &mut delivery,
            EpochScope::Local,
            HUB,
            &reads
        )),
        Err(refusal)
    );
    reads.finished();

    // A missing dormant binding is distinct from a failed candidate read.
    let reads = Reads::new([Step::SessionFailure(
        "platform".into(),
        DispatchError::SeamUnavailable,
    )]);
    let mut delivery = hinted_event(HUB);
    assert_eq!(
        ready(resolve_project(
            &mut delivery,
            EpochScope::Local,
            HUB,
            &reads
        )),
        Err(DispatchError::SeamUnavailable)
    );
    reads.finished();
    assert_eq!(delivery.project_id, None);
}

fn failed_candidate_steps() -> [Step; 5] {
    let failure = DispatchError::ProjectUnavailable {
        reason: "synthetic session lookup failure".into(),
    };
    [
        Step::SessionFailure("platform".into(), failure.clone()),
        Step::SessionFailure("terminal".into(), failure.clone()),
        Step::CachedFailure(failure.clone()),
        Step::ActiveFailure(failure.clone()),
        Step::RecoverFailure(failure),
    ]
}

fn hinted_event(machine: &str) -> HookEvent {
    let mut delivery = event(Some("/work"), machine);
    delivery
        .metadata
        .insert("_platform_session_id".into(), json!("platform"));
    delivery.data.insert(
        "terminal_context".into(),
        json!({"gobby_session_id":"terminal"}),
    );
    delivery
}

#[test]
fn project_candidate_read_failures_continue_to_next_owned_candidate() {
    // Each suffix is strict: a successful next candidate suppresses every
    // later read. Capture the complete table even when a row fails.
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (failed, next, expected_source) in [
        (
            1,
            Step::Session("terminal".into(), Some(row(HUB, B))),
            ProjectSource::TerminalContext,
        ),
        (
            2,
            Step::Cached(Some(row(HUB, B))),
            ProjectSource::ExistingSession,
        ),
        (
            3,
            Step::Active(Some(row(HUB, B))),
            ProjectSource::ExistingSession,
        ),
        (
            4,
            Step::Recover(Some(row(HUB, B))),
            ProjectSource::ExistingSession,
        ),
        (
            5,
            Step::Local(Some("/work".into()), Ok(Some(B.into()))),
            ProjectSource::Cwd,
        ),
    ] {
        let reads = Reads::new(
            failed_candidate_steps()
                .into_iter()
                .take(failed)
                .chain([next]),
        );
        let mut event = hinted_event(HUB);
        let resolution = ready(resolve_project(&mut event, EpochScope::Local, HUB, &reads));
        observed.push((
            failed,
            resolution,
            event.project_id,
            event.data.get("project_id").cloned(),
            reads.0.lock().unwrap().len(),
        ));
        expected.push((
            failed,
            Ok(found(B, expected_source)),
            Some(B.into()),
            Some(json!(B)),
            0,
        ));
    }
    assert_eq!(observed, expected);
}

#[test]
fn project_candidate_read_failures_reach_only_remote_owned_checkout() {
    let reads = Reads::new(
        failed_candidate_steps()
            .into_iter()
            .chain([Step::Checkout(NODE.into(), vec![checkout("/work", B)])]),
    );
    let mut event = hinted_event(NODE);
    assert_eq!(
        ready(resolve_project(
            &mut event,
            EpochScope::Remote(NODE.parse().unwrap()),
            HUB,
            &reads
        )),
        Ok(found(B, ProjectSource::Cwd))
    );
    reads.finished();
    assert_eq!(event.project_id.as_deref(), Some(B));
    assert_eq!(event.data.get("project_id"), Some(&json!(B)));
}

const PROBE_CWD: &str = "/private/tmp/gobby-contract-probe-42/work";
const PROBE_GLOBAL: &str = "00000000-0000-0000-0000-000000000002";

#[test]
fn project_local_contract_probe_projects_global_without_resolver() {
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (cwd, data_cwd) in [
        (Some(PROBE_CWD), None),
        (None, Some("/tmp/nested/gobby-contract-probe-7")),
    ] {
        let chosen = cwd.or(data_cwd).unwrap();
        let reads = Reads::new(
            empty_lookups()
                .into_iter()
                .chain([Step::Local(Some(chosen.into()), Ok(Some(B.into())))]),
        );
        let mut delivery = event(cwd, HUB);
        if let Some(data_cwd) = data_cwd {
            delivery.data.insert("cwd".into(), json!(data_cwd));
        }
        let resolution = ready(resolve_project(
            &mut delivery,
            EpochScope::Local,
            HUB,
            &reads,
        ));
        observed.push((
            chosen,
            resolution,
            delivery.project_id,
            delivery.data.get("project_id").cloned(),
            reads.0.lock().unwrap().len(),
        ));
        expected.push((
            chosen,
            Ok(found(PROBE_GLOBAL, ProjectSource::ContractProbe)),
            Some(PROBE_GLOBAL.into()),
            Some(json!(PROBE_GLOBAL)),
            1, // The local resolver must not consume its sentinel step.
        ));
    }
    assert_eq!(observed, expected);
}

#[test]
fn project_non_probe_cwds_use_local_resolver_born_passing() {
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for cwd in [
        "/private/tmp/plain-gobby-contract-probe-42",
        "/private/tmpish/gobby-contract-probe-42",
        "tmp/gobby-contract-probe-42",
    ] {
        let reads = Reads::new(
            empty_lookups()
                .into_iter()
                .chain([Step::Local(Some(cwd.into()), Ok(Some(B.into())))]),
        );
        let mut delivery = event(Some(cwd), HUB);
        let resolution = ready(resolve_project(
            &mut delivery,
            EpochScope::Local,
            HUB,
            &reads,
        ));
        observed.push((
            cwd,
            resolution,
            delivery.project_id,
            delivery.data.get("project_id").cloned(),
            reads.0.lock().unwrap().len(),
        ));
        expected.push((
            cwd,
            Ok(found(B, ProjectSource::Cwd)),
            Some(B.into()),
            Some(json!(B)),
            0,
        ));
    }
    assert_eq!(observed, expected);
}

#[test]
fn project_remote_probe_marker_still_requires_checkout_born_passing() {
    let mut observed = Vec::new();
    for rows in [vec![checkout("/private/tmp", B)], vec![]] {
        let reads = Reads::new(
            empty_lookups()
                .into_iter()
                .chain([Step::Checkout(NODE.into(), rows)]),
        );
        let mut delivery = event(Some(PROBE_CWD), NODE);
        delivery.project_id = Some(A.into());
        delivery.data.insert("project_id".into(), json!(A));
        let resolution = ready(resolve_project(
            &mut delivery,
            EpochScope::Remote(NODE.parse().unwrap()),
            HUB,
            &reads,
        ));
        observed.push((
            resolution,
            delivery.project_id,
            delivery.data.get("project_id").cloned(),
            reads.0.lock().unwrap().len(),
        ));
    }
    assert_eq!(
        observed,
        vec![
            (
                Ok(found(B, ProjectSource::Cwd)),
                Some(B.into()),
                Some(json!(B)),
                0
            ),
            (
                Err(DispatchError::NodeCheckoutUnavailable {
                    machine_id: NODE.into()
                }),
                None,
                None,
                0
            ),
        ],
    );
}

#[test]
fn project_probe_marker_preserves_existing_project_precedence_born_passing() {
    let mut explicit = event(Some(PROBE_CWD), HUB);
    explicit.project_id = Some(B.into());
    let mut platform = hinted_event(HUB);
    platform.cwd = Some(PROBE_CWD.into());
    let mut terminal = platform.clone();
    terminal.metadata.remove("_platform_session_id");
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (mut delivery, steps, source) in [
        (explicit, vec![], ProjectSource::Explicit),
        (
            platform,
            vec![Step::Session("platform".into(), Some(row(HUB, B)))],
            ProjectSource::PlatformSession,
        ),
        (
            terminal,
            vec![Step::Session("terminal".into(), Some(row(HUB, B)))],
            ProjectSource::TerminalContext,
        ),
        (
            event(Some(PROBE_CWD), HUB),
            vec![Step::Cached(Some(row(HUB, B)))],
            ProjectSource::ExistingSession,
        ),
        (
            event(Some(PROBE_CWD), HUB),
            vec![Step::Cached(None), Step::Active(Some(row(HUB, B)))],
            ProjectSource::ExistingSession,
        ),
        (
            event(Some(PROBE_CWD), HUB),
            vec![
                Step::Cached(None),
                Step::Active(None),
                Step::Recover(Some(row(HUB, B))),
            ],
            ProjectSource::ExistingSession,
        ),
    ] {
        let reads = Reads::new(steps);
        let resolution = ready(resolve_project(
            &mut delivery,
            EpochScope::Local,
            HUB,
            &reads,
        ));
        observed.push((
            resolution,
            delivery.project_id,
            delivery.data.get("project_id").cloned(),
            reads.0.lock().unwrap().len(),
        ));
        expected.push((Ok(found(B, source)), Some(B.into()), Some(json!(B)), 0));
    }
    assert_eq!(observed, expected);
}
