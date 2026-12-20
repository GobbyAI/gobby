//! The after-tool ledger reconcile (hooks.py:714-745, ledger_reconcile.py:51-140) through the
//! real driver, lifecycle and hub store: after the session's own successful git activity, one
//! exact-path status over the admitted checkout's ledger paths releases the clean ones, and both
//! ledger keys are reread from the store before the dirty facts are answered.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_core::git_child::{GitChildError, GitExit, GitOutput};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_runtime::classifier::ValidationDetectionConfig;
use gobby_workflows::definitions::StoredRule;
use gobby_workflows::engine::driver::{
    DeliveryOwnership, DriverError, DriverInput, DriverOutcome, PassProject, RuleDriver,
};
use gobby_workflows::engine::eval_context::{ProjectRecord, ReleaseBounds};
use gobby_workflows::engine::native_driver::{
    BlockAuditRow, CheckoutRoots, ClaimMerge, DriverStore, HubDriverStore, ReleaseError,
};
use gobby_workflows::engine::observers::Read;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::engine::{
    CheckoutChanges, ClaimedTaskCarriers, CleanLedgerRelease, FactReads, FoundWorkAssistantRow,
    FoundWorkLinkedTask, OwnershipReadError, PathOwners, StopSessionRow, UnclaimedFoundWorkRow,
    git_changed_paths, git_conflicted_paths,
};
use gobby_workflows::event::{HookEventType, SessionSource};
use gobby_workflows::evidence::{TranscriptEvidenceReads, TranscriptScope};
use gobby_workflows::seams::PathKind;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::driver_cases::{Admission, Probe, event, input, note_row, subject_with_store};
use crate::lifecycle_rewrite::{Seams, subject};
use crate::ownership_release::fixture_fact_reads;
use crate::step_state_fixtures::seed_step_fixture;
use crate::support::{fixture_pool, fixture_runtime, migrated_database};

const ROOT: &str = "/fixture/reconcile";
const ELSEWHERE: &str = "/fixture/reconcile-other";
const SEEN: &str = "fixture_reconcile_dirty_seen";
const FILES: &str = "session_dirty_files";
const CHECKOUTS: &str = "session_dirty_file_checkouts";
const LIVE: &str = "task_live_edit_starts";
const LATE: &str = "late.rs";
const PROJECT: u128 = 45;

/// What `git status` answers for the reconcile's exact paths.
#[derive(Clone, Copy)]
enum Status {
    Porcelain(&'static str),
    Unavailable,
}

/// How the store wrapper departs from the hub store.
#[derive(Clone, Copy, PartialEq)]
enum StoreMode {
    Plain,
    /// The first load fails, so the driver runs on empty, unpersisted variables.
    DegradedLoad,
    /// Every load after the first fails: the reread after a release.
    RereadFails,
    /// The release answers this error without reaching the hub store.
    ReleaseFails(ReleaseError),
    /// Another writer appends a ledger path after the reread, just before the final merge.
    AppendBeforeMerge,
}

/// Lent reads that script `git status` and record each status argv; every other read is the
/// shared ownership fixture's.
struct LedgerReads {
    inner: Box<dyn FactReads>,
    status: Status,
    statuses: Mutex<Vec<Vec<String>>>,
}

impl LedgerReads {
    fn new(status: Status) -> Self {
        Self {
            inner: Box::new(fixture_fact_reads(None, false)),
            status,
            statuses: Mutex::new(Vec::new()),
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

impl FactReads for LedgerReads {
    fn checkout_root<'a>(&'a self, raw: &'a str) -> BoxFut<'a, Read<String>> {
        self.inner.checkout_root(raw)
    }

    fn worktree_branch_owner<'a>(
        &'a self,
        project_id: &'a str,
        branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        self.inner.worktree_branch_owner(project_id, branch)
    }

    fn clone_branch_owner<'a>(
        &'a self,
        project_id: &'a str,
        branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        self.inner.clone_branch_owner(project_id, branch)
    }

    fn git<'a>(
        &'a self,
        cwd: &'a str,
        args: &'a [&'a str],
        timeout: Duration,
    ) -> BoxFut<'a, Result<GitOutput, GitChildError>> {
        if !args.contains(&"status") {
            return self.inner.git(cwd, args, timeout);
        }
        let mut recorded = vec![cwd.to_owned()];
        recorded.extend(args.iter().map(|arg| (*arg).to_owned()));
        self.statuses
            .lock()
            .expect("fixture statuses")
            .push(recorded);
        let reply = match self.status {
            Status::Porcelain(stdout) => git_reply(0, stdout),
            Status::Unavailable => git_reply(128, ""),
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
        project_id: &'a str,
    ) -> BoxFut<'a, Read<(String, String)>> {
        self.inner.main_checkout_target(project_id)
    }

    fn session_has_capability<'a>(
        &'a self,
        session_id: &'a str,
        capability: &'a str,
    ) -> BoxFut<'a, Read<bool>> {
        self.inner.session_has_capability(session_id, capability)
    }

    fn active_coordination_wait_count<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<u64>> {
        self.inner.active_coordination_wait_count(session_id)
    }

    fn has_active_agent_wait<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<bool>> {
        self.inner.has_active_agent_wait(session_id)
    }

    fn all_tasks_have_durable_stop_wait<'a>(
        &'a self,
        task_ids: &'a [&'a str],
    ) -> BoxFut<'a, Read<bool>> {
        self.inner.all_tasks_have_durable_stop_wait(task_ids)
    }

    fn path_kinds<'a>(
        &'a self,
        cwd: Option<&'a str>,
        paths: &'a [&'a str],
    ) -> BoxFut<'a, Result<Vec<PathKind>, OwnershipReadError>> {
        self.inner.path_kinds(cwd, paths)
    }

    fn live_path_owners<'a>(
        &'a self,
        root: &'a str,
        exclude_session_id: &'a str,
        paths: Option<&'a BTreeSet<String>>,
    ) -> BoxFut<'a, Result<PathOwners, OwnershipReadError>> {
        self.inner.live_path_owners(root, exclude_session_id, paths)
    }

    fn operation_identity<'a>(
        &'a self,
        root: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, OwnershipReadError>> {
        self.inner.operation_identity(root)
    }

    fn file_fingerprints<'a>(
        &'a self,
        root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, BTreeMap<String, Read<Option<String>>>> {
        self.inner.file_fingerprints(root, paths)
    }

    fn resolve_edit_target<'a>(
        &'a self,
        raw: &'a str,
        cwd: Option<&'a str>,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<(String, String)>, OwnershipReadError>> {
        self.inner.resolve_edit_target(raw, cwd, project_id)
    }

    fn git_backed_targets<'a>(
        &'a self,
        root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Result<BTreeSet<String>, OwnershipReadError>> {
        self.inner.git_backed_targets(root, paths)
    }

    fn claimed_task_carriers<'a>(
        &'a self,
        session_id: &'a str,
        root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Result<ClaimedTaskCarriers, OwnershipReadError>> {
        self.inner.claimed_task_carriers(session_id, root, paths)
    }

    fn has_calls_in_flight<'a>(
        &'a self,
        root: &'a str,
        current_execution_id: Option<&'a str>,
    ) -> BoxFut<'a, Read<bool>> {
        self.inner.has_calls_in_flight(root, current_execution_id)
    }

    fn unclaimed_found_work_candidates<'a>(
        &'a self,
        session_id: &'a str,
        armed_after: OffsetDateTime,
    ) -> BoxFut<'a, Read<Vec<UnclaimedFoundWorkRow>>> {
        self.inner
            .unclaimed_found_work_candidates(session_id, armed_after)
    }

    fn found_work_assistant_row<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<FoundWorkAssistantRow>> {
        self.inner.found_work_assistant_row(session_id)
    }

    fn found_work_linked_tasks<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<Vec<FoundWorkLinkedTask>>> {
        self.inner.found_work_linked_tasks(session_id)
    }

    fn found_work_stop_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<StopSessionRow>> {
        self.inner.found_work_stop_session(session_id)
    }

    fn found_work_validation_settings(&self) -> BoxFut<'_, Read<ValidationDetectionConfig>> {
        self.inner.found_work_validation_settings()
    }

    fn found_work_project_metadata<'a>(
        &'a self,
        project_path: &'a str,
    ) -> BoxFut<'a, Read<Map<String, Value>>> {
        self.inner.found_work_project_metadata(project_path)
    }

    fn found_work_transcript<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<(TranscriptScope, Box<dyn TranscriptEvidenceReads + Send>)>> {
        self.inner.found_work_transcript(session_id)
    }

    fn confirm_found_work_shirk<'a>(
        &'a self,
        message: &'a str,
        user_prompt: &'a str,
    ) -> BoxFut<'a, Read<bool>> {
        self.inner.confirm_found_work_shirk(message, user_prompt)
    }

    fn found_work_session_live<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<bool>> {
        self.inner.found_work_session_live(session_id)
    }

    fn found_work_scratchpad_scope<'a>(
        &'a self,
        project_path: Option<&'a str>,
        paths: &'a [&'a str],
    ) -> BoxFut<'a, Read<bool>> {
        self.inner.found_work_scratchpad_scope(project_path, paths)
    }
}

/// The hub store, with the departures `mode` names.
struct LedgerStore<'p> {
    inner: HubDriverStore<'p>,
    pool: &'p Pool,
    mode: StoreMode,
    loads: AtomicUsize,
}

impl DriverStore for LedgerStore<'_> {
    fn base_merge_checkout<'a>(
        &'a self,
        session_id: Uuid,
        project_id: Uuid,
        checkout_root: &'a Path,
        origin: EpochScope,
    ) -> BoxFut<'a, Option<PathBuf>> {
        self.inner
            .base_merge_checkout(session_id, project_id, checkout_root, origin)
    }

    fn checkout_roots<'a>(
        &'a self,
        origin: EpochScope,
        project_id: Uuid,
        overlay: Option<&'a str>,
    ) -> BoxFut<'a, Result<CheckoutRoots, DriverError>> {
        self.inner.checkout_roots(origin, project_id, overlay)
    }

    fn project(&self, project_id: Uuid) -> BoxFut<'_, Result<Option<ProjectRecord>, DriverError>> {
        self.inner.project(project_id)
    }

    fn target_task_commit_presence(
        &self,
        project_id: Uuid,
        task_id: Uuid,
    ) -> BoxFut<'_, Result<Option<bool>, DriverError>> {
        self.inner.target_task_commit_presence(project_id, task_id)
    }

    fn release_clean_ledger<'a>(
        &'a self,
        releases: &'a [CleanLedgerRelease],
        bounds: ReleaseBounds,
        deadline: Instant,
    ) -> BoxFut<'a, Result<(), ReleaseError>> {
        match self.mode {
            StoreMode::ReleaseFails(error) => Box::pin(async move { Err(error) }),
            _ => self.inner.release_clean_ledger(releases, bounds, deadline),
        }
    }

    fn load(&self, session_id: Uuid) -> BoxFut<'_, Result<Map<String, Value>, DriverError>> {
        let first = self.loads.fetch_add(1, Ordering::SeqCst) == 0;
        let fails = match self.mode {
            StoreMode::DegradedLoad => first,
            StoreMode::RereadFails => !first,
            _ => false,
        };
        if fails {
            return Box::pin(async { Err(DriverError::SeamUnavailable) });
        }
        self.inner.load(session_id)
    }

    fn merge<'a>(
        &'a self,
        session_id: Uuid,
        changes: &'a Map<String, Value>,
        claims: &'a ClaimMerge,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move {
            if self.mode == StoreMode::AppendBeforeMerge {
                let client = self.pool.get().await.expect("fixture client");
                client
                    .execute(
                        "UPDATE session_variables SET variables = jsonb_set(
                             jsonb_set(variables, '{session_dirty_files}',
                                       COALESCE(variables->'session_dirty_files', '[]'::jsonb)
                                           || $2::text::jsonb),
                             ARRAY['session_dirty_file_checkouts', $3::text],
                             COALESCE(variables #> ARRAY['session_dirty_file_checkouts', $3::text],
                                      '[]'::jsonb)
                                 || $2::text::jsonb)
                         WHERE session_id = $1::text::uuid",
                        &[&session_id.to_string(), &json!([LATE]).to_string(), &ROOT],
                    )
                    .await
                    .expect("append a ledger path after the reread");
            }
            self.inner.merge(session_id, changes, claims).await
        })
    }

    fn audit<'a>(
        &'a self,
        session_id: Uuid,
        step: &'a str,
        tool_name: &'a str,
        rows: &'a [BlockAuditRow<'a>],
    ) -> BoxFut<'a, ()> {
        self.inner.audit(session_id, step, tool_name, rows)
    }
}

/// One rule that records "dirty" while `has_dirty_files` holds and one that records "clear"
/// while it does not; an unknown name fires neither.
fn witnesses(trigger: &str) -> Vec<StoredRule> {
    [
        (10, "has_dirty_files", "dirty"),
        (11, "not has_dirty_files", "clear"),
    ]
    .into_iter()
    .map(|(id, when, value)| StoredRule {
        id: Uuid::from_u128(id),
        name: format!("fixture-reconcile-{id}"),
        priority: i32::try_from(id).expect("small fixture priority"),
        definition: Some(json!({
            "event": trigger,
            "mandatory": true,
            "when": when,
            "effects": [{"type": "set_variable", "variable": SEEN, "value": value}],
        })),
        ..note_row()
    })
    .collect()
}

/// One delivery's case: its event, the stored ledger, git's answer and the store's departure.
struct Case {
    data: Value,
    metadata: Value,
    ledger: Value,
    status: Status,
    mode: StoreMode,
    lent: bool,
}

impl Case {
    fn after_tool(data: Value, ledger: Value, status: Status) -> Self {
        Self {
            data,
            metadata: json!({}),
            ledger,
            status,
            mode: StoreMode::Plain,
            lent: true,
        }
    }
}

/// What one delivery left: its answer, the stored row, and each status argv it ran.
struct Run {
    outcome: Result<DriverOutcome, DriverError>,
    stored: Value,
    statuses: Vec<Vec<String>>,
}

impl Run {
    fn seen(&self) -> Option<&str> {
        let outcome = self.outcome.as_ref().expect("a completed delivery");
        outcome.eager_changes.get(SEEN).and_then(Value::as_str)
    }

    /// The final merge carries no ledger key: the store owns the reconciled ledger.
    fn assert_no_ledger_writeback(&self) {
        let outcome = self.outcome.as_ref().expect("a completed delivery");
        for key in [FILES, CHECKOUTS, LIVE] {
            assert!(
                !outcome.eager_changes.contains_key(key),
                "the merge must not write {key} back: {:?}",
                outcome.eager_changes
            );
        }
    }
}

fn deliver(case: Case) -> Option<Run> {
    let db = migrated_database()?;
    let session = Uuid::from_u128(0x0e1_0001);
    seed_step_fixture(db.url(), session);
    let pool = fixture_pool(db.url());
    let store = LedgerStore {
        inner: HubDriverStore::new(&pool),
        pool: &pool,
        mode: case.mode,
        loads: AtomicUsize::new(0),
    };
    let driver = subject_with_store(
        witnesses("after_tool"),
        Arc::new(Probe::default()),
        Arc::new(subject(Seams::default())),
        store,
    );
    let reads = LedgerReads::new(case.status);
    let (outcome, stored) = fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables, updated_at)
                 VALUES ($1::text::uuid, $2::text::jsonb, CURRENT_TIMESTAMP)",
                &[&session.to_string(), &case.ledger.to_string()],
            )
            .await
            .expect("seed the session ledger");

        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        let mut hook = event(SessionSource::Claude);
        hook.event_type = HookEventType::AfterTool;
        hook.cwd = Some(ROOT.into());
        hook.data = case.data.as_object().expect("fixture data").clone();
        hook.metadata
            .extend(case.metadata.as_object().expect("fixture metadata").clone());
        let mut admission = Admission(0);
        let outcome = driver
            .evaluate(DriverInput {
                project: PassProject::Project(Uuid::from_u128(PROJECT)),
                ownership: case.lent.then(|| DeliveryOwnership {
                    reads: &reads,
                    project_path: ROOT.into(),
                }),
                ..input(&mut hook, Some(session), &classes, &mut admission)
            })
            .await;
        let stored = client
            .query_one(
                "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
                &[&session.to_string()],
            )
            .await
            .expect("read the session row")
            .get::<_, String>(0);
        (outcome, stored)
    });
    Some(Run {
        outcome,
        stored: serde_json::from_str(&stored).expect("decode the session row"),
        statuses: reads.statuses.into_inner().expect("fixture statuses"),
    })
}

fn bash(command: &str) -> Value {
    json!({"tool_name": "Bash", "tool_input": {"command": command}})
}

fn commit() -> Value {
    bash("git commit -m fixture")
}

/// Two paths under the admitted checkout, both with open live-edit intervals.
fn two_paths() -> Value {
    json!({
        FILES: ["a.rs", "b.rs"],
        CHECKOUTS: {ROOT: ["a.rs", "b.rs"]},
        LIVE: {"t1": {ROOT: {"a.rs": 1, "b.rs": 2}}},
    })
}

fn ledger_of(stored: &Value) -> (Value, Value) {
    (stored[FILES].clone(), stored[CHECKOUTS].clone())
}

/// Every ledger key, the live-edit intervals included, is as seeded.
fn assert_ledger_kept(run: &Run, seeded: &Value, label: &str) {
    for key in [FILES, CHECKOUTS, LIVE] {
        assert_eq!(run.stored.get(key), seeded.get(key), "{label}: {key}");
    }
}

/// The status argv ledger_reconcile.py:105 runs through daemon_git.py:375, over `paths`.
fn status_argv(paths: &[&str]) -> Vec<String> {
    let mut argv: Vec<String> = [
        ROOT,
        "-c",
        "core.fsmonitor=false",
        "--literal-pathspecs",
        "--no-optional-locks",
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
        "--",
    ]
    .iter()
    .map(|arg| (*arg).to_owned())
    .collect();
    argv.extend(paths.iter().map(|path| (*path).to_owned()));
    argv
}

/// A successful git command releases each ledger path git reports clean, ends its live-edit
/// interval, and the dirty fact answers from the reconciled ledger.
#[test]
fn isolated_git_activity_releases_clean_ledger_paths() {
    let Some(run) = deliver(Case::after_tool(
        commit(),
        two_paths(),
        Status::Porcelain(" M b.rs\0"),
    )) else {
        return;
    };
    assert_eq!(run.statuses, vec![status_argv(&["a.rs", "b.rs"])]);
    assert_eq!(
        ledger_of(&run.stored),
        (json!(["b.rs"]), json!({ROOT: ["b.rs"]}))
    );
    assert_eq!(run.stored[LIVE], json!({"t1": {ROOT: {"b.rs": 2}}}));
    assert_eq!(run.seen(), Some("dirty"));
    run.assert_no_ledger_writeback();
}

/// When git reports every ledger path clean, the ledger empties and the fact answers clear.
#[test]
fn isolated_all_clean_ledger_answers_clear() {
    let Some(run) = deliver(Case::after_tool(
        commit(),
        two_paths(),
        Status::Porcelain(""),
    )) else {
        return;
    };
    assert_eq!(run.stored[FILES], json!([]));
    assert_eq!(run.seen(), Some("clear"));
    run.assert_no_ledger_writeback();
}

/// A successful commit link through the task server is git activity too
/// (ledger_reconcile.py:58).
#[test]
fn isolated_commit_link_success_reconciles() {
    let link = json!({
        "tool_name": "mcp__gobby__call_tool",
        "mcp_server": "gobby-tasks",
        "mcp_tool": "link_commit",
        "tool_input": {
            "server_name": "gobby-tasks",
            "tool_name": "link_commit",
            "arguments": {"task_id": "fixture-task", "commit_sha": "abc1234"},
        },
    });
    let Some(run) = deliver(Case::after_tool(link, two_paths(), Status::Porcelain(""))) else {
        return;
    };
    assert_eq!(run.statuses, vec![status_argv(&["a.rs", "b.rs"])]);
    assert_eq!(run.stored[FILES], json!([]));
    assert_eq!(run.seen(), Some("clear"));
}

/// A malformed commit-link input raises in Python's detector, outside the observer guard, and
/// fails the evaluation (hooks.py:866); the ledger is left alone.
#[test]
fn isolated_malformed_commit_link_input_fails_the_delivery() {
    // A string `tool_input` is decoded, and dropped when it is not JSON, before any observer or
    // detector reads it; a truthy non-mapping `arguments` inside a mapping input reaches them.
    let close = json!({
        "tool_name": "mcp__gobby-tasks__close_task",
        "mcp_server": "gobby-tasks",
        "mcp_tool": "close_task",
        "tool_input": {"arguments": "fixture text"},
        "tool_output": {"result": {"closed": true}},
    });
    let Some(run) = deliver(Case::after_tool(close, two_paths(), Status::Porcelain(""))) else {
        return;
    };
    assert!(
        matches!(run.outcome, Err(DriverError::InputUnavailable)),
        "a malformed commit-link input fails the delivery"
    );
    assert!(run.statuses.is_empty());
    assert_ledger_kept(&run, &two_paths(), "malformed link");
}

/// Events that are not the session's own successful git activity run no status and release
/// nothing; the fact answers from the unreconciled ledger.
#[test]
fn isolated_without_git_activity_the_ledger_stays() {
    let mut failed = Case::after_tool(commit(), two_paths(), Status::Porcelain(""));
    failed.metadata = json!({"is_failure": true});
    let cases = [
        (
            "stash",
            Case::after_tool(bash("git stash"), two_paths(), Status::Porcelain("")),
        ),
        (
            "stash beside a commit",
            Case::after_tool(
                bash("git commit -m fixture && git stash pop"),
                two_paths(),
                Status::Porcelain(""),
            ),
        ),
        ("failed shell", failed),
        (
            "plain shell",
            Case::after_tool(bash("ls src"), two_paths(), Status::Porcelain("")),
        ),
        (
            "git inside a word",
            Case::after_tool(bash("echo digit"), two_paths(), Status::Porcelain("")),
        ),
    ];
    for (label, case) in cases {
        let Some(run) = deliver(case) else {
            return;
        };
        assert!(run.statuses.is_empty(), "{label}: {:?}", run.statuses);
        assert_ledger_kept(&run, &two_paths(), label);
        assert_eq!(run.seen(), Some("dirty"), "{label}");
    }
}

/// An unavailable status releases nothing (ledger_reconcile.py:106-115), and the fact answers
/// from the unreconciled ledger.
#[test]
fn isolated_unavailable_status_releases_nothing() {
    let Some(run) = deliver(Case::after_tool(commit(), two_paths(), Status::Unavailable)) else {
        return;
    };
    assert_eq!(run.statuses.len(), 1);
    assert_ledger_kept(&run, &two_paths(), "unavailable status");
    assert_eq!(run.seen(), Some("dirty"));
}

/// A directory ledger path covering a dirty child stays (ledger_reconcile.py:119-123).
#[test]
fn isolated_directory_ledger_over_a_dirty_child_stays() {
    let ledger = json!({FILES: ["src"], CHECKOUTS: {ROOT: ["src"]}});
    let Some(run) = deliver(Case::after_tool(
        commit(),
        ledger.clone(),
        Status::Porcelain("?? src/new.rs\0"),
    )) else {
        return;
    };
    assert_eq!(run.statuses, vec![status_argv(&["src"])]);
    assert_ledger_kept(&run, &ledger, "directory");
    assert_eq!(run.seen(), Some("dirty"));
}

/// A path recorded only under another checkout is neither queried nor released
/// (ledger_reconcile.py:61-85).
#[test]
fn isolated_another_checkouts_path_is_not_queried() {
    let ledger = json!({
        FILES: ["a.rs", "z.rs"],
        CHECKOUTS: {ROOT: ["a.rs"], ELSEWHERE: ["z.rs"]},
    });
    let Some(run) = deliver(Case::after_tool(commit(), ledger, Status::Porcelain(""))) else {
        return;
    };
    assert_eq!(run.statuses, vec![status_argv(&["a.rs"])]);
    assert_eq!(
        ledger_of(&run.stored),
        (json!(["z.rs"]), json!({ELSEWHERE: ["z.rs"]}))
    );
    assert_eq!(run.seen(), Some("dirty"));
}

/// Without lent reads there is no admitted checkout to query: nothing runs or changes.
#[test]
fn isolated_unanchored_delivery_skips_the_reconcile() {
    let mut case = Case::after_tool(commit(), two_paths(), Status::Porcelain(""));
    case.lent = false;
    let Some(run) = deliver(case) else {
        return;
    };
    assert!(run.statuses.is_empty());
    assert_ledger_kept(&run, &two_paths(), "unanchored");
}

/// A failed variable load skips the reconcile (hooks.py:721): no status, no release.
#[test]
fn isolated_degraded_load_skips_the_reconcile() {
    let mut case = Case::after_tool(commit(), two_paths(), Status::Porcelain(""));
    case.mode = StoreMode::DegradedLoad;
    let Some(run) = deliver(case) else {
        return;
    };
    assert!(run.outcome.is_ok(), "a degraded load still completes");
    assert!(run.statuses.is_empty());
    assert_ledger_kept(&run, &two_paths(), "degraded load");
}

/// A failed reread after a committed release fails the delivery: the release stays, and no
/// stale fact or write-back is published.
#[test]
fn isolated_failed_reread_keeps_the_release_and_fails() {
    let mut case = Case::after_tool(commit(), two_paths(), Status::Porcelain(""));
    case.mode = StoreMode::RereadFails;
    let Some(run) = deliver(case) else {
        return;
    };
    assert!(
        matches!(run.outcome, Err(DriverError::SeamUnavailable)),
        "a failed reread fails the delivery"
    );
    assert_eq!(run.stored[FILES], json!([]));
    assert!(run.stored.get(SEEN).is_none(), "nothing was merged");
}

/// A failed release fails the delivery: a timeout as the deadline, a database failure as an
/// unavailable seam.
#[test]
fn isolated_failed_release_fails_the_delivery() {
    for (error, expected) in [
        (ReleaseError::TimedOut, DriverError::DeadlineExceeded),
        (ReleaseError::Database, DriverError::SeamUnavailable),
    ] {
        let mut case = Case::after_tool(commit(), two_paths(), Status::Porcelain(""));
        case.mode = StoreMode::ReleaseFails(error);
        let Some(run) = deliver(case) else {
            return;
        };
        let answered = run.outcome.as_ref().err();
        assert!(
            answered.is_some_and(|answered| {
                std::mem::discriminant(answered) == std::mem::discriminant(&expected)
            }),
            "{error:?} fails the delivery as {expected:?}"
        );
        assert_ledger_kept(&run, &two_paths(), "failed release");
    }
}

/// A ledger path another writer appends after the reread survives the final merge: the store
/// owns the reconciled ledger, and the pass only reads it.
#[test]
fn isolated_append_after_the_reread_survives_the_merge() {
    let ledger = json!({FILES: ["a.rs"], CHECKOUTS: {ROOT: ["a.rs"]}});
    let mut case = Case::after_tool(commit(), ledger, Status::Porcelain(""));
    case.mode = StoreMode::AppendBeforeMerge;
    let Some(run) = deliver(case) else {
        return;
    };
    assert_eq!(run.seen(), Some("clear"));
    assert_eq!(
        ledger_of(&run.stored),
        (json!([LATE]), json!({ROOT: [LATE]}))
    );
    run.assert_no_ledger_writeback();
}
