//! The commit-review facts through the real driver and lifecycle with the delivery's reads lent:
//! the three before-tool review fields (hooks.py:651-670, code_review_scope.py:399) and the
//! after-tool foreign-landing value (hooks.py:672-681, code_review_freshness.py:125). Each
//! positive witness is a non-blocking `set_variable`, so neither a fact default nor a fail-closed
//! condition can satisfy it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use gobby_core::git_child::{GitChildError, GitExit, GitOutput};
use gobby_core::route_family::BoxFut;
use gobby_runtime::classifier::ValidationDetectionConfig;
use gobby_workflows::definitions::StoredRule;
use gobby_workflows::engine::driver::{DeliveryOwnership, DriverInput, PassProject, RuleDriver};
use gobby_workflows::engine::observers::Read;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::engine::{
    CheckoutChanges, ClaimedTaskCarriers, FactReads, FoundWorkAssistantRow, FoundWorkLinkedTask,
    OwnershipReadError, PathOwners, StopSessionRow, UnclaimedFoundWorkRow, git_changed_paths,
    git_conflicted_paths,
};
use gobby_workflows::event::{HookEventType, SessionSource};
use gobby_workflows::evidence::{TranscriptEvidenceReads, TranscriptScope};
use gobby_workflows::seams::PathKind;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::driver_cases::{Admission, Probe, event, input, note_row, subject};
use crate::lifecycle_rewrite::{Seams, subject as lifecycle};
use crate::ownership_release::fixture_fact_reads;

const ROOT: &str = "/synthetic/review/main";
const SESSION: Uuid = Uuid::from_u128(0x0c0_0501);
const PROJECT: Uuid = Uuid::from_u128(0x0c0_0502);
const FOREIGN_OWNER: Uuid = Uuid::from_u128(0x0c0_0503);
const INTEGRATION: &str = "fixture-integration";
const HEAD: &str = "1111111111111111111111111111111111111111";
const TARGET: &str = "2222222222222222222222222222222222222222";
const BASE: &str = "3333333333333333333333333333333333333333";

const EXEMPT: &str = "fixture_review_exempt";
const PLAN_ONLY: &str = "fixture_plan_only";
const OWNED: &str = "fixture_owned_reviewable";
const LANDING: &str = "fixture_foreign_landing";

const FAST_FORWARD: &str = "git merge --ff-only fixture-feature";
const COMMIT: &str = "git commit -m fixture-commit";
const LANDING_MERGE: &str = "git merge fixture-feature";

/// A checkout at ROOT whose Git answers are scripted; every other read is the shared world's.
struct ReviewWorld {
    base: Box<dyn FactReads>,
    /// The staged paths a `diff --cached` reports, NUL-separated; None fails the diff.
    staged: Option<&'static str>,
    /// The `--git-common-dir` answer, which places the checkout beside main or elsewhere.
    common_dir: &'static str,
    main: Read<(String, String)>,
    owner: Read<Option<String>>,
}

impl ReviewWorld {
    fn new() -> Self {
        Self {
            base: Box::new(fixture_fact_reads(None, false)),
            staged: Some(""),
            common_dir: "/synthetic/review/main/.git\n",
            main: Read::Available((ROOT.into(), INTEGRATION.into())),
            owner: Read::Missing,
        }
    }
}

fn git_reply(code: i32, stdout: &str) -> Result<GitOutput, GitChildError> {
    Ok(GitOutput {
        status: GitExit::Code(code),
        stdout: stdout.as_bytes().to_vec(),
        stderr: Vec::new(),
    })
}

fn owner_read(read: &Read<Option<String>>) -> Read<Option<String>> {
    match read {
        Read::Available(owner) => Read::Available(owner.clone()),
        Read::Missing => Read::Missing,
        Read::Unavailable => Read::Unavailable,
    }
}

impl FactReads for ReviewWorld {
    fn checkout_root<'a>(&'a self, raw: &'a str) -> BoxFut<'a, Read<String>> {
        Box::pin(async move { Read::Available(raw.trim_end_matches('/').to_owned()) })
    }

    fn worktree_branch_owner<'a>(
        &'a self,
        _project_id: &'a str,
        _branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        let owner = owner_read(&self.owner);
        Box::pin(async move { owner })
    }

    fn clone_branch_owner<'a>(
        &'a self,
        _project_id: &'a str,
        _branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        Box::pin(async { Read::Missing })
    }

    /// HEAD is an ancestor of the target and the target adds nothing beyond HEAD and the
    /// integration branch, so a fast-forward to it is proved reviewed when main is shared.
    fn git<'a>(
        &'a self,
        _cwd: &'a str,
        args: &'a [&'a str],
        _timeout: Duration,
    ) -> BoxFut<'a, Result<GitOutput, GitChildError>> {
        let has = |word: &str| args.contains(&word);
        let integration = format!("refs/heads/{INTEGRATION}^{{commit}}");
        let reply = if has("--show-toplevel") {
            git_reply(0, "/synthetic/review/main\n")
        } else if has("--git-common-dir") {
            git_reply(0, self.common_dir)
        } else if has("--verify") {
            match args.last().copied() {
                Some("HEAD") => git_reply(0, &format!("{HEAD}\n")),
                Some("fixture-feature^{commit}") => git_reply(0, &format!("{TARGET}\n")),
                Some(reference) if reference == integration => git_reply(0, &format!("{BASE}\n")),
                _ => git_reply(128, ""),
            }
        } else if has("diff") && has("--cached") && !has("HEAD") {
            match self.staged {
                Some(staged) => git_reply(0, staged),
                None => git_reply(128, ""),
            }
        } else if ["merge-base", "rev-list", "diff", "ls-files"]
            .iter()
            .any(|word| has(word))
        {
            git_reply(0, "")
        } else {
            Err(GitChildError::SpawnFailed)
        };
        Box::pin(async move { reply })
    }

    fn changed_paths<'a>(
        &'a self,
        cwd: &'a str,
        changes: CheckoutChanges<'a>,
    ) -> BoxFut<'a, Result<GitOutput, GitChildError>> {
        Box::pin(git_changed_paths(self, cwd, changes))
    }

    fn conflicted_paths<'a>(
        &'a self,
        root: &'a str,
    ) -> BoxFut<'a, Result<GitOutput, GitChildError>> {
        Box::pin(git_conflicted_paths(self, root))
    }

    fn main_checkout_target<'a>(
        &'a self,
        _project_id: &'a str,
    ) -> BoxFut<'a, Read<(String, String)>> {
        let main = match &self.main {
            Read::Available(target) => Read::Available(target.clone()),
            Read::Missing => Read::Missing,
            Read::Unavailable => Read::Unavailable,
        };
        Box::pin(async move { main })
    }

    fn session_has_capability<'a>(
        &'a self,
        session_id: &'a str,
        capability: &'a str,
    ) -> BoxFut<'a, Read<bool>> {
        self.base.session_has_capability(session_id, capability)
    }

    fn active_coordination_wait_count<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<u64>> {
        self.base.active_coordination_wait_count(session_id)
    }

    fn has_active_agent_wait<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<bool>> {
        self.base.has_active_agent_wait(session_id)
    }

    fn all_tasks_have_durable_stop_wait<'a>(
        &'a self,
        task_ids: &'a [&'a str],
    ) -> BoxFut<'a, Read<bool>> {
        self.base.all_tasks_have_durable_stop_wait(task_ids)
    }

    fn path_kinds<'a>(
        &'a self,
        cwd: Option<&'a str>,
        paths: &'a [&'a str],
    ) -> BoxFut<'a, Result<Vec<PathKind>, OwnershipReadError>> {
        self.base.path_kinds(cwd, paths)
    }

    fn live_path_owners<'a>(
        &'a self,
        root: &'a str,
        exclude_session_id: &'a str,
        paths: Option<&'a BTreeSet<String>>,
    ) -> BoxFut<'a, Result<PathOwners, OwnershipReadError>> {
        self.base.live_path_owners(root, exclude_session_id, paths)
    }

    fn operation_identity<'a>(
        &'a self,
        root: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, OwnershipReadError>> {
        self.base.operation_identity(root)
    }

    fn file_fingerprints<'a>(
        &'a self,
        root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, BTreeMap<String, Read<Option<String>>>> {
        self.base.file_fingerprints(root, paths)
    }

    fn resolve_edit_target<'a>(
        &'a self,
        raw: &'a str,
        cwd: Option<&'a str>,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<(String, String)>, OwnershipReadError>> {
        self.base.resolve_edit_target(raw, cwd, project_id)
    }

    fn git_backed_targets<'a>(
        &'a self,
        root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Result<BTreeSet<String>, OwnershipReadError>> {
        self.base.git_backed_targets(root, paths)
    }

    fn claimed_task_carriers<'a>(
        &'a self,
        session_id: &'a str,
        root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Result<ClaimedTaskCarriers, OwnershipReadError>> {
        self.base.claimed_task_carriers(session_id, root, paths)
    }

    fn has_calls_in_flight<'a>(
        &'a self,
        root: &'a str,
        current_execution_id: Option<&'a str>,
    ) -> BoxFut<'a, Read<bool>> {
        self.base.has_calls_in_flight(root, current_execution_id)
    }

    fn unclaimed_found_work_candidates<'a>(
        &'a self,
        session_id: &'a str,
        armed_after: OffsetDateTime,
    ) -> BoxFut<'a, Read<Vec<UnclaimedFoundWorkRow>>> {
        self.base
            .unclaimed_found_work_candidates(session_id, armed_after)
    }

    fn found_work_assistant_row<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<FoundWorkAssistantRow>> {
        self.base.found_work_assistant_row(session_id)
    }

    fn found_work_linked_tasks<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<Vec<FoundWorkLinkedTask>>> {
        self.base.found_work_linked_tasks(session_id)
    }

    fn found_work_stop_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<StopSessionRow>> {
        self.base.found_work_stop_session(session_id)
    }

    fn found_work_validation_settings(&self) -> BoxFut<'_, Read<ValidationDetectionConfig>> {
        self.base.found_work_validation_settings()
    }

    fn found_work_project_metadata<'a>(
        &'a self,
        project_path: &'a str,
    ) -> BoxFut<'a, Read<Map<String, Value>>> {
        self.base.found_work_project_metadata(project_path)
    }

    fn found_work_transcript<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<(TranscriptScope, Box<dyn TranscriptEvidenceReads + Send>)>> {
        self.base.found_work_transcript(session_id)
    }

    fn confirm_found_work_shirk<'a>(
        &'a self,
        message: &'a str,
        user_prompt: &'a str,
    ) -> BoxFut<'a, Read<bool>> {
        self.base.confirm_found_work_shirk(message, user_prompt)
    }

    fn found_work_session_live<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<bool>> {
        self.base.found_work_session_live(session_id)
    }

    fn found_work_scratchpad_scope<'a>(
        &'a self,
        project_path: Option<&'a str>,
        paths: &'a [&'a str],
    ) -> BoxFut<'a, Read<bool>> {
        self.base.found_work_scratchpad_scope(project_path, paths)
    }
}

/// A non-blocking rule that records `variable` when `when` holds on `trigger`.
fn witness(id: u128, trigger: &str, when: &str, variable: &str) -> StoredRule {
    StoredRule {
        id: Uuid::from_u128(id),
        name: format!("fixture-witness-{id}"),
        definition: Some(json!({
            "event": trigger,
            "mandatory": true,
            "when": when,
            "effects": [{"type": "set_variable", "variable": variable, "value": true}]
        })),
        ..note_row()
    }
}

fn witnesses() -> Vec<StoredRule> {
    let mut rows = Vec::new();
    for (offset, trigger) in [(0, "before_tool"), (10, "after_tool")] {
        rows.extend([
            witness(
                0x0c0_0510 + offset,
                trigger,
                "not commit_has_reviewable_paths",
                EXEMPT,
            ),
            witness(
                0x0c0_0511 + offset,
                trigger,
                "commit_records_only_plan_paths",
                PLAN_ONLY,
            ),
            witness(
                0x0c0_0512 + offset,
                trigger,
                "'src/lib.rs' in session_owned_reviewable_paths",
                OWNED,
            ),
            witness(
                0x0c0_0513 + offset,
                trigger,
                "foreign_landing_merge",
                LANDING,
            ),
        ]);
    }
    rows
}

/// One delivery of the shell `command` at ROOT; `lent` is the admitted project path the reads
/// are lent with, None lends no reads. Returns the witness variables the pass recorded.
async fn deliver(
    kind: HookEventType,
    session: Option<Uuid>,
    command: &str,
    world: &ReviewWorld,
    lent: Option<&str>,
    stored: Map<String, Value>,
) -> BTreeSet<String> {
    let probe = Arc::new(Probe::default());
    probe
        .persisted
        .lock()
        .expect("fixture variables")
        .extend(stored);
    let driver = subject(witnesses(), probe, Arc::new(lifecycle(Seams::default())));
    let mut hook = event(SessionSource::Claude);
    hook.event_type = kind;
    hook.cwd = Some(ROOT.into());
    hook.data = json!({"tool_name": "Bash", "tool_input": {"command": command}})
        .as_object()
        .cloned()
        .expect("fixture data object");
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut admission = Admission::default();
    let outcome = driver
        .evaluate(DriverInput {
            project: PassProject::Project(PROJECT),
            ownership: lent.map(|project_path| DeliveryOwnership {
                reads: world,
                project_path: project_path.into(),
            }),
            ..input(&mut hook, session, &classes, &mut admission)
        })
        .await
        .expect("complete the admitted fixture delivery");
    assert_eq!(admission.0, 1, "the driver releases the admission slot");
    [EXEMPT, PLAN_ONLY, OWNED, LANDING]
        .into_iter()
        .filter(|name| outcome.eager_changes.get(*name) == Some(&json!(true)))
        .map(str::to_owned)
        .collect()
}

fn seen(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// code_review_scope.py:430-447: a fast-forward whose checkout shares the registered main
/// checkout and adds nothing beyond HEAD and the integration branch is proved exempt, with or
/// without a session (hooks.py:651-653 needs only the project path).
#[tokio::test]
async fn proved_fast_forward_is_exempt_from_review() {
    let world = ReviewWorld::new();
    for session in [Some(SESSION), None] {
        let witnessed = deliver(
            HookEventType::BeforeTool,
            session,
            FAST_FORWARD,
            &world,
            Some(ROOT),
            Map::new(),
        )
        .await;
        assert_eq!(witnessed, seen(&[EXEMPT]), "session {session:?}");
    }
}

/// A fast-forward stays reviewable unless every proof holds: a checkout that does not share
/// main, a missing or unreadable main target, no lent reads, an empty admitted project path,
/// and the after-tool event, where the before-tool fields keep their defaults.
#[tokio::test]
async fn unproved_fast_forward_stays_reviewable() {
    let foreign = ReviewWorld {
        common_dir: "/synthetic/review/elsewhere/.git\n",
        ..ReviewWorld::new()
    };
    let missing = ReviewWorld {
        main: Read::Missing,
        ..ReviewWorld::new()
    };
    let unavailable = ReviewWorld {
        main: Read::Unavailable,
        ..ReviewWorld::new()
    };
    let proved = ReviewWorld::new();
    for (case, kind, world, lent) in [
        (
            "foreign checkout",
            HookEventType::BeforeTool,
            &foreign,
            Some(ROOT),
        ),
        (
            "missing main",
            HookEventType::BeforeTool,
            &missing,
            Some(ROOT),
        ),
        (
            "unreadable main",
            HookEventType::BeforeTool,
            &unavailable,
            Some(ROOT),
        ),
        ("no reads", HookEventType::BeforeTool, &proved, None),
        (
            "empty project path",
            HookEventType::BeforeTool,
            &proved,
            Some(""),
        ),
        ("after tool", HookEventType::AfterTool, &proved, Some(ROOT)),
    ] {
        let witnessed = deliver(kind, Some(SESSION), FAST_FORWARD, world, lent, Map::new()).await;
        assert_eq!(witnessed, seen(&[]), "{case}");
    }
}

/// code_review_scope.py:442-460: a commit recording only plan documents has nothing OCR
/// reviews and says so; a failed staged diff stays reviewable with no plan answer.
#[tokio::test]
async fn plan_only_commit_is_projected() {
    let plans = ReviewWorld {
        staged: Some(".gobby/plans/fixture.md\0"),
        ..ReviewWorld::new()
    };
    let witnessed = deliver(
        HookEventType::BeforeTool,
        Some(SESSION),
        COMMIT,
        &plans,
        Some(ROOT),
        Map::new(),
    )
    .await;
    assert_eq!(witnessed, seen(&[EXEMPT, PLAN_ONLY]));

    let failed = ReviewWorld {
        staged: None,
        ..ReviewWorld::new()
    };
    let witnessed = deliver(
        HookEventType::BeforeTool,
        Some(SESSION),
        COMMIT,
        &failed,
        Some(ROOT),
        Map::new(),
    )
    .await;
    assert_eq!(witnessed, seen(&[]));
}

/// code_review_scope.py:461-475: the session's own dirty reviewable paths are exposed; a path
/// the session recorded only in another checkout is not, and the commit stays reviewable.
#[tokio::test]
async fn session_owned_reviewable_paths_are_projected() {
    let world = ReviewWorld {
        staged: Some("src/lib.rs\0README.md\0"),
        ..ReviewWorld::new()
    };
    let here = json!({"session_dirty_files": ["src/lib.rs"]});
    let witnessed = deliver(
        HookEventType::BeforeTool,
        Some(SESSION),
        COMMIT,
        &world,
        Some(ROOT),
        here.as_object().cloned().expect("fixture variables"),
    )
    .await;
    assert_eq!(witnessed, seen(&[OWNED]));

    let elsewhere = json!({
        "session_dirty_files": ["src/lib.rs"],
        "session_dirty_file_checkouts": {"/synthetic/review/other": ["src/lib.rs"]},
    });
    let witnessed = deliver(
        HookEventType::BeforeTool,
        Some(SESSION),
        COMMIT,
        &world,
        Some(ROOT),
        elsewhere.as_object().cloned().expect("fixture variables"),
    )
    .await;
    assert_eq!(witnessed, seen(&[]));
}

/// code_review_freshness.py:125-157: after a merge of a registered branch another session
/// owns, the landing is foreign; hooks.py:672 needs a session and a project, not a path.
#[tokio::test]
async fn foreign_landing_merge_is_projected_after_tool() {
    let world = ReviewWorld {
        owner: Read::Available(Some(FOREIGN_OWNER.to_string())),
        ..ReviewWorld::new()
    };
    // Through rtk it is the same merge; Python does not read that form (operator decision, #27661).
    let through_rtk = format!("rtk -v {LANDING_MERGE}");
    for command in [LANDING_MERGE, &through_rtk] {
        for lent in [ROOT, ""] {
            let witnessed = deliver(
                HookEventType::AfterTool,
                Some(SESSION),
                command,
                &world,
                Some(lent),
                Map::new(),
            )
            .await;
            assert_eq!(
                witnessed,
                seen(&[LANDING]),
                "{command}, project path {lent:?}"
            );
        }
    }
}

/// An unknown rtk option proves no landing and cannot hide a second reviewed Git call.
#[tokio::test]
async fn an_unknown_rtk_option_never_proves_a_foreign_landing() {
    let world = ReviewWorld {
        owner: Read::Available(Some(FOREIGN_OWNER.to_string())),
        ..ReviewWorld::new()
    };
    for command in [
        format!("rtk --unknown {LANDING_MERGE}"),
        format!("{LANDING_MERGE} && rtk --unknown value git commit -m sample"),
    ] {
        let witnessed = deliver(
            HookEventType::AfterTool,
            Some(SESSION),
            &command,
            &world,
            Some(ROOT),
            Map::new(),
        )
        .await;
        assert_eq!(witnessed, seen(&[]), "{command}");
    }
}

/// Any ownership ambiguity spends freshness: the session's own branch, an unregistered or
/// unreadable owner, no session, no lent reads, and the before-tool event all answer false.
#[tokio::test]
async fn ambiguous_landing_merge_is_not_foreign() {
    let foreign = ReviewWorld {
        owner: Read::Available(Some(FOREIGN_OWNER.to_string())),
        ..ReviewWorld::new()
    };
    let own = ReviewWorld {
        owner: Read::Available(Some(SESSION.to_string())),
        ..ReviewWorld::new()
    };
    let unowned = ReviewWorld {
        owner: Read::Available(None),
        ..ReviewWorld::new()
    };
    let unregistered = ReviewWorld::new();
    let unavailable = ReviewWorld {
        owner: Read::Unavailable,
        ..ReviewWorld::new()
    };
    let after = HookEventType::AfterTool;
    for (case, kind, session, world, lent) in [
        ("own branch", after, Some(SESSION), &own, Some(ROOT)),
        ("no owner", after, Some(SESSION), &unowned, Some(ROOT)),
        (
            "unregistered",
            after,
            Some(SESSION),
            &unregistered,
            Some(ROOT),
        ),
        ("unreadable", after, Some(SESSION), &unavailable, Some(ROOT)),
        ("no session", after, None, &foreign, Some(ROOT)),
        ("no reads", after, Some(SESSION), &foreign, None),
        (
            "before tool",
            HookEventType::BeforeTool,
            Some(SESSION),
            &foreign,
            Some(ROOT),
        ),
    ] {
        let witnessed = deliver(kind, session, LANDING_MERGE, world, lent, Map::new()).await;
        assert!(!witnessed.contains(LANDING), "{case}: {witnessed:?}");
    }
}
