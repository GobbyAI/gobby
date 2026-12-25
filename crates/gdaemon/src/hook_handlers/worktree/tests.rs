use std::collections::VecDeque;
use std::sync::Mutex;

use gobby_workflows::event::HookEventType;
use serde_json::{Value, json};

use super::*;
use crate::hook_handlers::test_support::event;

const REPO: &str = "fixture-project";
const NAME: &str = "feature-parser";
const CREATED: &str = "fixture-project-feature-parser";
const OLD: &str = "old-checkout";
const BASE: &str = "base-commit";
const PROJECT: Uuid = Uuid::from_u128(1);
const STALE: Uuid = Uuid::from_u128(2);
const NEW: Uuid = Uuid::from_u128(3);
const LEAVING: Uuid = Uuid::from_u128(4);

fn project(project_id: Option<Uuid>) -> CreateProject {
    CreateProject {
        repo: REPO.into(),
        project_id,
    }
}

fn base() -> PinnedBase {
    PinnedBase {
        branch: "main".into(),
        commit: BASE.into(),
    }
}

fn record(path: &str) -> Record {
    Record {
        id: STALE,
        project_id: PROJECT,
        path: path.into(),
        branch: NAME.into(),
        base_branch: "main".into(),
    }
}

fn fault<T>(message: &str) -> Effect<T> {
    Err(WorktreeFailure(message.into()))
}

#[derive(Debug)]
enum Step {
    Resolve(Effect<Option<CreateProject>>),
    Select(Effect<PinnedBase>),
    Registry(bool),
    FindBranch(Effect<Option<Record>>),
    Exists(bool),
    Head(Effect<Option<String>>),
    Cargo(&'static str, Effect<()>),
    Tip(Effect<Option<String>>),
    ClearRegistration(Effect<()>),
    Path,
    Create(BranchMode, Effect<()>),
    DeleteRecord(Uuid, Effect<()>),
    CreateRecord(BranchMode, Effect<Uuid>),
    Sidecar(BranchMode, Effect<()>),
    Hooks(Effect<()>),
    Pin(Effect<()>),
    Rollback(BranchMode, Effect<()>),
    Repo(&'static str, Option<&'static str>),
    Foreign(Effect<bool>),
    FindPath(Effect<Option<Record>>),
    Deleted(&'static str, Effect<bool>),
    Occupied(Option<Uuid>, Effect<bool>),
    Remove(&'static str, Option<Uuid>, Effect<()>),
    Adopt(Recovered),
}

struct Recording {
    scope: HookScope,
    script: Mutex<VecDeque<Step>>,
}

impl Recording {
    fn next(&self, method: &str) -> Step {
        self.script
            .lock()
            .expect("script lock")
            .pop_front()
            .unwrap_or_else(|| panic!("unexpected call to {method}"))
    }
}

macro_rules! step {
    ($ports:ident, $pattern:pat => $value:expr) => {
        match $ports.next(stringify!($pattern)) {
            $pattern => $value,
            other => panic!("expected {}, got {other:?}", stringify!($pattern)),
        }
    };
}

fn check_create(request: &CreateCheckout<'_>, mode: BranchMode) {
    assert_eq!(request.project.repo, Path::new(REPO));
    assert_eq!(request.name, NAME);
    assert_eq!(request.base, &base());
    assert_eq!(request.path, Path::new(CREATED));
    assert_eq!(request.mode, mode);
}

impl WorktreePorts for Recording {
    fn scope(&self) -> HookScope {
        self.scope
    }

    fn registry_enabled(&self) -> bool {
        step!(self, Step::Registry(result) => result)
    }

    async fn resolve_create_project(&self, cwd: Option<&Path>) -> Effect<Option<CreateProject>> {
        assert_eq!(cwd, Some(Path::new(REPO)));
        step!(self, Step::Resolve(result) => result)
    }

    async fn select_base(&self, project: &CreateProject) -> Effect<PinnedBase> {
        assert_eq!(project.repo, Path::new(REPO));
        step!(self, Step::Select(result) => result)
    }

    async fn find_branch(&self, project_id: Uuid, name: &str) -> Effect<Option<Record>> {
        assert_eq!((project_id, name), (PROJECT, NAME));
        step!(self, Step::FindBranch(result) => result)
    }

    async fn checkout_exists(&self, record: &Record) -> bool {
        assert_eq!(record, &self::record(OLD));
        step!(self, Step::Exists(result) => result)
    }

    async fn read_checkout_head(
        &self,
        project: &CreateProject,
        record: &Record,
    ) -> Effect<Option<String>> {
        assert_eq!(project, &self::project(Some(PROJECT)));
        assert_eq!(record, &self::record(OLD));
        step!(self, Step::Head(result) => result)
    }

    async fn cleanup_cargo(&self, record: &Record) -> Effect<()> {
        step!(self, Step::Cargo(path, result) => {
            assert_eq!(record, &self::record(path));
            result
        })
    }

    async fn read_branch_tip(&self, project: &CreateProject, name: &str) -> Effect<Option<String>> {
        assert_eq!((project.repo.as_path(), name), (Path::new(REPO), NAME));
        step!(self, Step::Tip(result) => result)
    }

    async fn remove_missing_registration(
        &self,
        project: &CreateProject,
        name: &str,
        commit: &str,
    ) -> Effect<()> {
        assert_eq!(
            (project.repo.as_path(), name, commit),
            (Path::new(REPO), NAME, BASE)
        );
        step!(self, Step::ClearRegistration(result) => result)
    }

    fn create_path(&self, project: &CreateProject, name: &str) -> PathBuf {
        assert_eq!((project.repo.as_path(), name), (Path::new(REPO), NAME));
        step!(self, Step::Path => CREATED.into())
    }

    async fn create_checkout(&self, request: &CreateCheckout<'_>) -> Effect<()> {
        step!(self, Step::Create(mode, result) => {
            check_create(request, mode);
            result
        })
    }

    async fn delete_record(&self, id: Uuid) -> Effect<()> {
        step!(self, Step::DeleteRecord(expected, result) => {
            assert_eq!(id, expected);
            result
        })
    }

    async fn create_record(&self, request: &CreateCheckout<'_>, project_id: Uuid) -> Effect<Uuid> {
        assert_eq!(project_id, PROJECT);
        step!(self, Step::CreateRecord(mode, result) => {
            check_create(request, mode);
            result
        })
    }

    async fn copy_project_metadata(&self, request: &CreateCheckout<'_>) -> Effect<()> {
        step!(self, Step::Sidecar(mode, result) => {
            check_create(request, mode);
            result
        })
    }

    async fn install_provider_hooks(&self, path: &Path) -> Effect<()> {
        assert_eq!(path, Path::new(CREATED));
        step!(self, Step::Hooks(result) => result)
    }

    async fn pin_index(&self, path: &Path) -> Effect<()> {
        assert_eq!(path, Path::new(CREATED));
        step!(self, Step::Pin(result) => result)
    }

    async fn rollback_checkout(&self, request: &CreateCheckout<'_>) -> Effect<()> {
        step!(self, Step::Rollback(mode, result) => {
            check_create(request, mode);
            result
        })
    }

    async fn find_repo(&self, path: &Path) -> Option<PathBuf> {
        step!(self, Step::Repo(expected, result) => {
            assert_eq!(path, Path::new(expected));
            result.map(PathBuf::from)
        })
    }

    async fn owned_elsewhere(&self, path: &Path) -> Effect<bool> {
        assert_eq!(path, Path::new(CREATED));
        step!(self, Step::Foreign(result) => result)
    }

    async fn find_path(&self, path: &Path) -> Effect<Option<Record>> {
        assert_eq!(path, Path::new(CREATED));
        step!(self, Step::FindPath(result) => result)
    }

    async fn probe_deleted(&self, repo: &Path, record: &Record) -> Effect<bool> {
        step!(self, Step::Deleted(expected, result) => {
            assert_eq!(repo, Path::new(expected));
            assert_eq!(record, &self::record(CREATED));
            result
        })
    }

    async fn occupied(
        &self,
        path: &Path,
        record_id: Option<Uuid>,
        leaving_session: Option<Uuid>,
    ) -> Effect<bool> {
        assert_eq!(path, Path::new(CREATED));
        assert_eq!(leaving_session, Some(LEAVING));
        step!(self, Step::Occupied(expected, result) => {
            assert_eq!(record_id, expected);
            result
        })
    }

    async fn remove_checkout(&self, request: &RemoveCheckout<'_>) -> Effect<()> {
        assert_eq!(request.path, Path::new(CREATED));
        assert_eq!(request.leaving_session, Some(LEAVING));
        step!(self, Step::Remove(repo, expected, result) => {
            assert_eq!(request.repo, Path::new(repo));
            assert_eq!(request.record.map(|entry| entry.id), expected);
            if let Some(entry) = request.record {
                assert_eq!(entry, &record(CREATED));
            }
            result
        })
    }

    async fn adopt_partial(
        &self,
        request: &CreateCheckout<'_>,
        recovery: &Recovery<'_>,
    ) -> Recovered {
        check_create(request, BranchMode::Reuse);
        assert_eq!(recovery.spool_key, SPOOL_KEY);
        step!(self, Step::Adopt(result) => result)
    }
}

const SPOOL_KEY: &str = "fixture-spool-key";

const LOCAL: HookScope = HookScope::Local {
    session_id: Some(LEAVING),
};

fn input(kind: HookEventType, data: Value, cwd: Option<&str>) -> HookEvent {
    let mut event = event(kind);
    event.cwd = cwd.map(str::to_owned);
    event.data = data.as_object().expect("fixture payload").clone();
    event
}

async fn exercise(input: HookEvent, scope: HookScope, steps: Vec<Step>) -> HookResponse {
    exercise_recovering(input, scope, steps, None).await
}

async fn exercise_recovering(
    mut input: HookEvent,
    scope: HookScope,
    steps: Vec<Step>,
    recovery: Option<&Recovery<'_>>,
) -> HookResponse {
    let ports = Recording {
        scope,
        script: Mutex::new(steps.into()),
    };
    let before = input.clone();
    let actual = match input.event_type {
        HookEventType::WorktreeCreate if recovery.is_some() => {
            worktree_create_recovering(&mut input, &ports, recovery).await
        }
        HookEventType::WorktreeCreate => worktree_create(&mut input, &ports).await,
        HookEventType::WorktreeRemove => worktree_remove(&mut input, &ports).await,
        other => panic!("unexpected fixture kind {other:?}"),
    };
    let response = actual.expect("handler must produce a response");
    assert!(response.context_parts.is_empty());
    assert_eq!(input.data, before.data);
    assert_eq!(input.metadata, before.metadata);
    let remaining = ports.script.into_inner().expect("script lock");
    assert!(remaining.is_empty(), "unconsumed port calls: {remaining:?}");
    response
}

fn allowed_path(path: &str) -> HookResponse {
    HookResponse {
        worktree_path: Some(path.into()),
        ..HookResponse::default()
    }
}

fn blocked(reason: &str) -> HookResponse {
    HookResponse {
        decision: HookDecision::Block,
        reason: Some(reason.into()),
        ..HookResponse::default()
    }
}

async fn create(steps: Vec<Step>) -> HookResponse {
    let input = input(
        HookEventType::WorktreeCreate,
        json!({"name": NAME}),
        Some(REPO),
    );
    exercise(input, LOCAL, steps).await
}

fn create_prefix(project_id: Option<Uuid>, registry: bool) -> Vec<Step> {
    let mut steps = vec![
        Step::Resolve(Ok(Some(project(project_id)))),
        Step::Select(Ok(base())),
        Step::Registry(registry),
    ];
    if registry && project_id.is_some() {
        steps.push(Step::FindBranch(Ok(None)));
    }
    steps
}

fn create_stale() -> Vec<Step> {
    vec![
        Step::Resolve(Ok(Some(project(Some(PROJECT))))),
        Step::Select(Ok(base())),
        Step::Registry(true),
        Step::FindBranch(Ok(Some(record(OLD)))),
        Step::Exists(false),
    ]
}

fn create_with_new_branch() -> Vec<Step> {
    let mut steps = create_prefix(Some(PROJECT), true);
    steps.extend([
        Step::Tip(Ok(None)),
        Step::Path,
        Step::Create(BranchMode::Create, Ok(())),
    ]);
    steps
}

#[tokio::test]
async fn create_node_leaves_checkout_and_registry_to_hub() {
    let input = input(
        HookEventType::WorktreeCreate,
        json!({"name": NAME}),
        Some(REPO),
    );
    assert_eq!(
        exercise(input, HookScope::Node, vec![]).await,
        HookResponse::default()
    );
}

#[tokio::test]
async fn create_without_name_allows_without_a_worktree_path() {
    for payload in [json!({}), json!({"name": 1}), json!({"name": "  "})] {
        let input = input(HookEventType::WorktreeCreate, payload, Some(REPO));
        assert_eq!(
            exercise(input, LOCAL, vec![]).await,
            HookResponse::default()
        );
    }
}

#[tokio::test]
async fn create_without_project_allows() {
    let steps = vec![Step::Resolve(Ok(None))];
    assert_eq!(create(steps).await, HookResponse::default());
}
#[tokio::test]
async fn create_project_resolution_failure_allows() {
    let steps = vec![Step::Resolve(fault("project unavailable"))];
    assert_eq!(create(steps).await, HookResponse::default());
}
#[tokio::test]
async fn create_base_failure_blocks() {
    let steps = vec![
        Step::Resolve(Ok(Some(project(Some(PROJECT))))),
        Step::Select(fault("base unavailable")),
    ];
    assert_eq!(
        create(steps).await,
        blocked("Cannot create branch 'feature-parser': base unavailable")
    );
}

fn existing_head(result: Effect<Option<String>>) -> Vec<Step> {
    vec![
        Step::Resolve(Ok(Some(project(Some(PROJECT))))),
        Step::Select(Ok(base())),
        Step::Registry(true),
        Step::FindBranch(Ok(Some(record(OLD)))),
        Step::Exists(true),
        Step::Head(result),
    ]
}

const EXISTING_MISMATCH: &str = "Existing worktree 'feature-parser' differs from selected commit; preserving it. Continue in that worktree directly, or choose a new worktree name.";

#[tokio::test]
async fn create_reuses_exact_checkout() {
    let steps = existing_head(Ok(Some(BASE.into())));
    assert_eq!(create(steps).await, allowed_path(OLD));
}
#[tokio::test]
async fn create_missing_checkout_head_blocks() {
    let steps = existing_head(Ok(None));
    assert_eq!(create(steps).await, blocked(EXISTING_MISMATCH));
}
#[tokio::test]
async fn create_different_checkout_head_blocks() {
    let steps = existing_head(Ok(Some("different".into())));
    assert_eq!(create(steps).await, blocked(EXISTING_MISMATCH));
}
#[tokio::test]
async fn create_failed_checkout_head_inspection_blocks() {
    let steps = existing_head(fault("inspection unavailable"));
    assert_eq!(
        create(steps).await,
        blocked("Cannot inspect worktree 'feature-parser': inspection unavailable")
    );
}
#[tokio::test]
async fn create_preserves_stale_record_when_cargo_cleanup_fails() {
    let steps = {
        let mut steps = create_stale();
        steps.push(Step::Cargo(OLD, fault("target busy")));
        steps
    };
    assert_eq!(
        create(steps).await,
        blocked("Cannot recreate branch 'feature-parser': target busy")
    );
}

#[tokio::test]
async fn create_stops_when_the_branch_lookup_fails() {
    let steps = vec![
        Step::Resolve(Ok(Some(project(Some(PROJECT))))),
        Step::Select(Ok(base())),
        Step::Registry(true),
        Step::FindBranch(fault("registry unavailable")),
    ];
    let ports = Recording {
        scope: LOCAL,
        script: Mutex::new(steps.into()),
    };
    let mut input = input(
        HookEventType::WorktreeCreate,
        json!({"name": NAME}),
        Some(REPO),
    );
    let error = worktree_create(&mut input, &ports)
        .await
        .expect_err("a failed lookup is no answer");
    assert!(
        matches!(&error, HandlerError::Handler { message } if message == "registry unavailable"),
        "{error:?}"
    );
    assert!(ports.script.into_inner().expect("script lock").is_empty());
}
#[tokio::test]
async fn create_rejects_branch_at_a_different_commit() {
    let steps = {
        let mut steps = create_prefix(Some(PROJECT), true);
        steps.push(Step::Tip(Ok(Some("different".into()))));
        steps
    };
    assert_eq!(
        create(steps).await,
        blocked(
            "Cannot create branch 'feature-parser': Existing branch 'feature-parser' differs from selected commit base-commit; refusing reuse"
        )
    );
}
#[tokio::test]
async fn create_branch_inspection_failure_blocks() {
    let steps = {
        let mut steps = create_prefix(Some(PROJECT), true);
        steps.push(Step::Tip(fault(
            "Cannot inspect branch 'feature-parser': bad ref",
        )));
        steps
    };
    assert_eq!(
        create(steps).await,
        blocked(
            "Cannot create branch 'feature-parser': Cannot inspect branch 'feature-parser': bad ref"
        )
    );
}
/// A detached replay of a rowless branch at the base commit, as far as adoption.
fn adoption(result: Recovered) -> Vec<Step> {
    let mut steps = create_prefix(Some(PROJECT), true);
    steps.extend([
        Step::Tip(Ok(Some(BASE.into()))),
        Step::Path,
        Step::Adopt(result),
    ]);
    steps
}

async fn replay(steps: Vec<Step>) -> HookResponse {
    let input = input(
        HookEventType::WorktreeCreate,
        json!({"name": NAME}),
        Some(REPO),
    );
    let recovery = Recovery {
        spool_key: SPOOL_KEY,
        detached_replay: true,
        witnesses: Path::new("fixture-witnesses"),
    };
    exercise_recovering(input, LOCAL, steps, Some(&recovery)).await
}

#[tokio::test]
async fn an_adoption_refusal_runs_no_setup_or_pin() {
    // The script ends at the refusal: any setup, pin, registration or rollback call fails.
    assert_eq!(
        replay(adoption(Recovered::Refused)).await,
        blocked(
            "Cannot recreate branch 'feature-parser': Branch checkout is still present; registration was preserved"
        )
    );
}

#[tokio::test]
async fn an_adopted_checkout_answers_its_path() {
    assert_eq!(
        replay(adoption(Recovered::Completed)).await,
        allowed_path(CREATED)
    );
}

#[tokio::test]
async fn an_adoption_pin_failure_blocks_without_rollback() {
    assert_eq!(
        replay(adoption(Recovered::PinFailed(WorktreeFailure(
            "index offline".into()
        ))))
        .await,
        blocked("Cannot pin code index for 'feature-parser': index offline")
    );
}

#[tokio::test]
async fn an_unwitnessed_replay_refuses_as_before() {
    let mut steps = adoption(Recovered::Unwitnessed);
    steps.push(Step::ClearRegistration(fault(PRESERVED)));
    assert_eq!(
        replay(steps).await,
        blocked(
            "Cannot recreate branch 'feature-parser': Branch checkout is still present; registration was preserved"
        )
    );
}

#[tokio::test]
async fn create_branch_registration_failure_blocks() {
    let steps = {
        let mut steps = create_prefix(Some(PROJECT), true);
        steps.extend([
            Step::Tip(Ok(Some(BASE.into()))),
            Step::ClearRegistration(fault("registration retained")),
        ]);
        steps
    };
    assert_eq!(
        create(steps).await,
        blocked("Cannot recreate branch 'feature-parser': registration retained")
    );
}
#[tokio::test]
async fn create_git_failure_blocks_before_record_and_setup() {
    let steps = {
        let mut steps = create_prefix(Some(PROJECT), true);
        steps.extend([
            Step::Tip(Ok(None)),
            Step::Path,
            Step::Create(BranchMode::Create, fault("git failed")),
        ]);
        steps
    };
    assert_eq!(
        create(steps).await,
        blocked("Cannot create branch 'feature-parser': git failed")
    );
}

#[tokio::test]
async fn create_new_checkout_registers_sets_up_and_pins() {
    let steps = {
        let mut steps = create_with_new_branch();
        steps.extend([
            Step::CreateRecord(BranchMode::Create, Ok(NEW)),
            Step::Sidecar(BranchMode::Create, Ok(())),
            Step::Hooks(Ok(())),
            Step::Pin(Ok(())),
        ]);
        steps
    };
    assert_eq!(create(steps).await, allowed_path(CREATED));
}

fn reuse_checkout() -> Vec<Step> {
    let mut steps = create_stale();
    steps.extend([
        Step::Cargo(OLD, Ok(())),
        Step::Tip(Ok(Some(BASE.into()))),
        Step::ClearRegistration(Ok(())),
        Step::Path,
        Step::Create(BranchMode::Reuse, Ok(())),
    ]);
    steps
}

#[tokio::test]
async fn create_reuses_exact_branch_and_replaces_stale_record() {
    let steps = {
        let mut steps = reuse_checkout();
        steps.extend([
            Step::DeleteRecord(STALE, Ok(())),
            Step::CreateRecord(BranchMode::Reuse, Ok(NEW)),
            Step::Sidecar(BranchMode::Reuse, Ok(())),
            Step::Hooks(Ok(())),
            Step::Pin(Ok(())),
        ]);
        steps
    };
    assert_eq!(create(steps).await, allowed_path(CREATED));
}

fn create_without_record(project_id: Option<Uuid>, registry: bool) -> Vec<Step> {
    let mut steps = create_prefix(project_id, registry);
    steps.extend([
        Step::Tip(Ok(None)),
        Step::Path,
        Step::Create(BranchMode::Create, Ok(())),
        Step::Sidecar(BranchMode::Create, Ok(())),
        Step::Hooks(Ok(())),
        Step::Pin(Ok(())),
    ]);
    steps
}

#[tokio::test]
async fn create_without_registry_still_sets_up_and_pins() {
    let steps = create_without_record(Some(PROJECT), false);
    assert_eq!(create(steps).await, allowed_path(CREATED));
}
#[tokio::test]
async fn create_without_project_id_still_sets_up_and_pins() {
    let steps = create_without_record(None, true);
    assert_eq!(create(steps).await, allowed_path(CREATED));
}

#[tokio::test]
async fn create_stale_record_delete_failure_skips_record_replacement() {
    let steps = {
        let mut steps = reuse_checkout();
        steps.extend([
            Step::DeleteRecord(STALE, fault("record still held")),
            Step::Sidecar(BranchMode::Reuse, Ok(())),
            Step::Hooks(Ok(())),
            Step::Pin(Ok(())),
        ]);
        steps
    };
    assert_eq!(create(steps).await, allowed_path(CREATED));
}
#[tokio::test]
async fn create_record_failure_still_runs_setup_and_pin() {
    let steps = {
        let mut steps = create_with_new_branch();
        steps.extend([
            Step::CreateRecord(BranchMode::Create, fault("registry unavailable")),
            Step::Sidecar(BranchMode::Create, Ok(())),
            Step::Hooks(Ok(())),
            Step::Pin(Ok(())),
        ]);
        steps
    };
    assert_eq!(create(steps).await, allowed_path(CREATED));
}
#[tokio::test]
async fn create_sidecar_failure_skips_hook_install_and_still_pins() {
    let steps = {
        let mut steps = create_with_new_branch();
        steps.extend([
            Step::CreateRecord(BranchMode::Create, Ok(NEW)),
            Step::Sidecar(BranchMode::Create, fault("sidecar unavailable")),
            Step::Pin(Ok(())),
        ]);
        steps
    };
    assert_eq!(create(steps).await, allowed_path(CREATED));
}
#[tokio::test]
async fn create_hook_install_failure_still_pins() {
    let steps = {
        let mut steps = create_with_new_branch();
        steps.extend([
            Step::CreateRecord(BranchMode::Create, Ok(NEW)),
            Step::Sidecar(BranchMode::Create, Ok(())),
            Step::Hooks(fault("installer unavailable")),
            Step::Pin(Ok(())),
        ]);
        steps
    };
    assert_eq!(create(steps).await, allowed_path(CREATED));
}
#[tokio::test]
async fn create_pin_failure_rolls_back_new_branch_before_deleting_record() {
    let steps = {
        let mut steps = create_with_new_branch();
        steps.extend([
            Step::CreateRecord(BranchMode::Create, Ok(NEW)),
            Step::Sidecar(BranchMode::Create, Ok(())),
            Step::Hooks(Ok(())),
            Step::Pin(fault("pin refused")),
            Step::Rollback(BranchMode::Create, Ok(())),
            Step::DeleteRecord(NEW, Ok(())),
        ]);
        steps
    };
    assert_eq!(
        create(steps).await,
        blocked("Cannot pin code index for 'feature-parser': pin refused")
    );
}

async fn remove(steps: Vec<Step>, cwd: Option<&str>) -> HookResponse {
    let event = input(
        HookEventType::WorktreeRemove,
        json!({"worktree_path": CREATED}),
        cwd,
    );
    exercise(event, LOCAL, steps).await
}

fn remove_prefix() -> Vec<Step> {
    vec![
        Step::Repo(CREATED, Some(REPO)),
        Step::Registry(true),
        Step::Foreign(Ok(false)),
    ]
}

fn remove_registered(probe: Effect<bool>) -> Vec<Step> {
    let mut steps = remove_prefix();
    steps.extend([
        Step::FindPath(Ok(Some(record(CREATED)))),
        Step::Deleted(REPO, probe),
    ]);
    steps
}

fn remove_registered_git(result: Effect<()>) -> Vec<Step> {
    let mut steps = remove_registered(Ok(false));
    steps.extend([
        Step::Occupied(Some(STALE), Ok(false)),
        Step::Remove(REPO, Some(STALE), result),
    ]);
    steps
}

#[tokio::test]
async fn remove_node_leaves_checkout_and_registry_to_hub() {
    let input = input(
        HookEventType::WorktreeRemove,
        json!({"worktree_path": CREATED}),
        Some(REPO),
    );
    assert_eq!(
        exercise(input, HookScope::Node, vec![]).await,
        HookResponse::default()
    );
}

#[tokio::test]
async fn remove_without_path_allows_without_cleanup() {
    for payload in [
        json!({}),
        json!({"worktree_path": 1}),
        json!({"worktree_path": "  "}),
    ] {
        let input = input(HookEventType::WorktreeRemove, payload, Some(REPO));
        assert_eq!(
            exercise(input, LOCAL, vec![]).await,
            HookResponse::default()
        );
    }
}

#[tokio::test]
async fn remove_registered_checkout_cleans_git_cargo_and_record_in_order() {
    let steps = {
        let mut steps = remove_registered_git(Ok(()));
        steps.extend([
            Step::Cargo(CREATED, Ok(())),
            Step::DeleteRecord(STALE, Ok(())),
        ]);
        steps
    };
    assert_eq!(remove(steps, Some(REPO)).await, HookResponse::default());
}
#[tokio::test]
async fn remove_foreign_machine_returns_before_any_local_effect() {
    let steps = vec![
        Step::Repo(CREATED, Some(REPO)),
        Step::Registry(true),
        Step::Foreign(Ok(true)),
    ];
    assert_eq!(remove(steps, Some(REPO)).await, HookResponse::default());
}
#[tokio::test]
async fn remove_ownership_lookup_failure_preserves_record() {
    let steps = vec![
        Step::Repo(CREATED, Some(REPO)),
        Step::Registry(true),
        Step::Foreign(fault("registry unavailable")),
        Step::Occupied(None, Ok(false)),
        Step::Remove(REPO, None, fault("local identity unavailable")),
    ];
    assert_eq!(remove(steps, Some(REPO)).await, HookResponse::default());
}
#[tokio::test]
async fn remove_record_lookup_failure_preserves_record() {
    let steps = {
        let mut steps = remove_prefix();
        steps.extend([
            Step::FindPath(fault("registry unavailable")),
            Step::Occupied(None, Ok(false)),
            Step::Remove(REPO, None, fault("local identity unavailable")),
        ]);
        steps
    };
    assert_eq!(remove(steps, Some(REPO)).await, HookResponse::default());
}
#[tokio::test]
async fn remove_occupied_checkout_returns_before_git() {
    let steps = {
        let mut steps = remove_registered(Ok(false));
        steps.push(Step::Occupied(Some(STALE), Ok(true)));
        steps
    };
    assert_eq!(remove(steps, Some(REPO)).await, HookResponse::default());
}
#[tokio::test]
async fn remove_occupancy_probe_error_returns_before_git() {
    let steps = {
        let mut steps = remove_registered(Ok(false));
        steps.push(Step::Occupied(Some(STALE), fault("occupancy unavailable")));
        steps
    };
    assert_eq!(remove(steps, Some(REPO)).await, HookResponse::default());
}
#[tokio::test]
async fn remove_retry_skips_git_after_confirmed_deletion() {
    let steps = {
        let mut steps = remove_registered(Ok(true));
        steps.extend([
            Step::Cargo(CREATED, Ok(())),
            Step::DeleteRecord(STALE, Ok(())),
        ]);
        steps
    };
    assert_eq!(remove(steps, Some(REPO)).await, HookResponse::default());
}
#[tokio::test]
async fn remove_missing_state_probe_failure_retains_record() {
    let steps = remove_registered(fault("could not verify Git state"));
    assert_eq!(remove(steps, Some(REPO)).await, HookResponse::default());
}
#[tokio::test]
async fn remove_git_failure_skips_cargo_and_record() {
    let steps = remove_registered_git(fault("git failed"));
    assert_eq!(remove(steps, Some(REPO)).await, HookResponse::default());
}
#[tokio::test]
async fn remove_cargo_failure_retains_record() {
    let steps = {
        let mut steps = remove_registered_git(Ok(()));
        steps.push(Step::Cargo(CREATED, fault("target busy")));
        steps
    };
    assert_eq!(remove(steps, Some(REPO)).await, HookResponse::default());
}
#[tokio::test]
async fn remove_record_delete_failure_still_allows() {
    let steps = {
        let mut steps = remove_registered_git(Ok(()));
        steps.extend([
            Step::Cargo(CREATED, Ok(())),
            Step::DeleteRecord(STALE, fault("record retained")),
        ]);
        steps
    };
    assert_eq!(remove(steps, Some(REPO)).await, HookResponse::default());
}
#[tokio::test]
async fn remove_uses_cwd_if_neither_path_resolves_to_repo() {
    let steps = vec![
        Step::Repo(CREATED, None),
        Step::Repo(REPO, None),
        Step::Registry(false),
        Step::Remove(REPO, None, fault("unverified repository")),
    ];
    assert_eq!(remove(steps, Some(REPO)).await, HookResponse::default());
}

#[tokio::test]
async fn remove_with_no_cwd_falls_back_to_guarded_path_candidate() {
    let response = remove(
        vec![
            Step::Repo(CREATED, None),
            Step::Registry(false),
            Step::Remove(CREATED, None, fault("unverified repository")),
        ],
        None,
    )
    .await;
    assert_eq!(response, HookResponse::default());
}

#[tokio::test]
async fn recorded_remove_uses_cwd_repo_and_checks_unregistered_path() {
    let corpus: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/pipeline/cases/handlers.json"
    )))
    .expect("recorded handler corpus");
    let case = corpus["cases"]
        .as_array()
        .expect("recorded cases")
        .iter()
        .find(|case| case["id"] == "claude-worktree-remove")
        .expect("recorded WorktreeRemove");
    let payload = &case["payload"];
    assert_eq!(payload["hook_event_name"], "WorktreeRemove");
    let render = |field: &str| {
        payload[field]
            .as_str()
            .expect("recorded string field")
            .replace("<project>", REPO)
    };
    assert_eq!(case["expect"]["native_output"], json!({"continue": true}));
    let recorded_registry_calls: Vec<_> = case["expect"]["collaborator_calls"]
        .as_array()
        .expect("recorded collaborator calls")
        .iter()
        .filter(|call| call["collaborator"] == "worktree_manager")
        .map(|call| call["method"].as_str().expect("recorded method"))
        .collect();
    assert_eq!(
        recorded_registry_calls,
        ["has_path_on_other_machine", "get_by_path", "db"]
    );

    let mut event = input(
        HookEventType::WorktreeRemove,
        json!({"worktree_path": render("worktree_path")}),
        Some(&render("cwd")),
    );
    event
        .metadata
        .insert("_platform_session_id".into(), json!(Uuid::nil()));
    let response = exercise(
        event,
        LOCAL,
        vec![
            Step::Repo(CREATED, None),
            Step::Repo(REPO, Some(REPO)),
            Step::Registry(true),
            Step::Foreign(Ok(false)),
            Step::FindPath(Ok(None)),
            Step::Occupied(None, Ok(false)),
            Step::Remove(REPO, None, fault("checkout already absent")),
        ],
    )
    .await;
    assert_eq!(response, HookResponse::default());
}
#[tokio::test]
async fn create_pin_failure_preserves_reused_branch_and_reason_when_cleanup_fails() {
    let steps = {
        let mut steps = reuse_checkout();
        steps.extend([
            Step::DeleteRecord(STALE, Ok(())),
            Step::CreateRecord(BranchMode::Reuse, Ok(NEW)),
            Step::Sidecar(BranchMode::Reuse, Ok(())),
            Step::Hooks(Ok(())),
            Step::Pin(fault("pin refused")),
            Step::Rollback(BranchMode::Reuse, fault("checkout busy")),
            Step::DeleteRecord(NEW, fault("registry unavailable")),
        ]);
        steps
    };
    assert_eq!(
        create(steps).await,
        blocked("Cannot pin code index for 'feature-parser': pin refused")
    );
}
#[tokio::test]
async fn create_pin_failure_without_new_record_only_rolls_back_git() {
    let steps = {
        let mut steps = create_with_new_branch();
        steps.extend([
            Step::CreateRecord(BranchMode::Create, fault("registry unavailable")),
            Step::Sidecar(BranchMode::Create, Ok(())),
            Step::Hooks(Ok(())),
            Step::Pin(fault("pin refused")),
            Step::Rollback(BranchMode::Create, Ok(())),
        ]);
        steps
    };
    assert_eq!(
        create(steps).await,
        blocked("Cannot pin code index for 'feature-parser': pin refused")
    );
}
