//! Per-delivery ownership reads through the real driver and lifecycle over the hub: supplied
//! reads release a clean ledger row; absent reads compute neither fact and release nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::git_child::{GitChildError, GitExit, GitOutput};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_runtime::classifier::ValidationDetectionConfig;
use gobby_workflows::engine::driver::{
    DeliveryOwnership, DriverError, DriverInput, PassProject, RuleDriver,
};
use gobby_workflows::engine::native_driver::HubDriverStore;
use gobby_workflows::engine::observers::Read;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::engine::{
    CheckoutChanges, ClaimedTaskCarriers, FactReads, ForeignPathOwner, FoundWorkAssistantRow,
    FoundWorkLinkedTask, OwnershipReadError, PathOwners, StopSessionRow, UnclaimedFoundWorkRow,
    git_changed_paths, git_conflicted_paths,
};
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use gobby_workflows::evidence::{
    EvidenceReadUnavailable, ReverseRequest, SuffixRequest, TranscriptEvidenceReads,
    TranscriptHandle, TranscriptScope,
};
use gobby_workflows::seams::{
    CheckoutFacts, NodeCheckoutBackend, NodeGitResult, NodeReadError, NodeReply, NodeRequest,
    PathFact, PathKind,
};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::driver_cases::{
    Admission, Probe, ProbeStore, event, input, note_row, subject_with_store,
};
use crate::lifecycle_rewrite::{Seams, subject};
use crate::step_state_fixtures::seed_step_fixture;
use crate::support::{fixture_pool, fixture_runtime, migrated_database};

const ROOT: &str = "/main";

/// One checkout at ROOT where a.rs is tracked, clean and held by `owner`.
struct World {
    owner: String,
    confirmation: Option<bool>,
    refuse_stop_metadata: bool,
    waits: WaitFixture,
}

pub(super) struct WaitFixture {
    pub session: Option<Uuid>,
    pub coordination_count: Option<u64>,
    pub agent_wait: bool,
    pub task_wait: bool,
    pub expected_task: Option<&'static str>,
    pub forbid_reads: bool,
}

impl Default for WaitFixture {
    fn default() -> Self {
        Self {
            session: None,
            coordination_count: Some(0),
            agent_wait: false,
            task_wait: false,
            expected_task: None,
            forbid_reads: false,
        }
    }
}

pub(super) fn fixture_fact_reads(
    confirmation: Option<bool>,
    refuse_stop_metadata: bool,
) -> impl FactReads {
    World {
        owner: Uuid::from_u128(0x0c0_0104).to_string(),
        confirmation,
        refuse_stop_metadata,
        waits: WaitFixture::default(),
    }
}

pub(super) fn fixture_wait_reads(waits: WaitFixture) -> impl FactReads {
    World {
        owner: Uuid::from_u128(0x0c0_0104).to_string(),
        confirmation: None,
        refuse_stop_metadata: false,
        waits,
    }
}

struct UnreadTranscript;

impl TranscriptEvidenceReads for UnreadTranscript {
    fn open_reverse(
        &mut self,
        _: &ReverseRequest<'_>,
    ) -> Result<Box<dyn TranscriptHandle + '_>, EvidenceReadUnavailable> {
        panic!("metadata refusal must precede transcript reads");
    }

    fn open_suffix(
        &mut self,
        _: &SuffixRequest<'_>,
    ) -> Result<Box<dyn TranscriptHandle + '_>, EvidenceReadUnavailable> {
        panic!("metadata refusal must precede transcript reads");
    }
}

fn git_reply(code: i32, stdout: &str) -> Result<GitOutput, GitChildError> {
    Ok(GitOutput {
        status: GitExit::Code(code),
        stdout: stdout.as_bytes().to_vec(),
        stderr: Vec::new(),
    })
}

impl FactReads for World {
    fn checkout_root<'a>(&'a self, raw: &'a str) -> BoxFut<'a, Read<String>> {
        Box::pin(async move { Read::Available(raw.to_owned()) })
    }

    fn worktree_branch_owner<'a>(
        &'a self,
        _project_id: &'a str,
        _branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        Box::pin(async { Read::Missing })
    }

    fn clone_branch_owner<'a>(
        &'a self,
        _project_id: &'a str,
        _branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        Box::pin(async { Read::Missing })
    }

    /// No operation in progress; ls-files lists a.rs, and neither diff nor status reports it.
    fn git<'a>(
        &'a self,
        _cwd: &'a str,
        args: &'a [&'a str],
        _timeout: Duration,
    ) -> BoxFut<'a, Result<GitOutput, GitChildError>> {
        let has = |word: &str| args.contains(&word);
        let reply = if has("--verify") {
            git_reply(128, "")
        } else if has("--git-path") {
            git_reply(
                0,
                "/main/.git\n/main/.git\n/main/.git/rebase-merge\n/main/.git/rebase-apply\n",
            )
        } else if has("--show-toplevel") {
            git_reply(0, "/main\n")
        } else if has("ls-files") {
            git_reply(0, "a.rs\0")
        } else if has("diff") || has("status") {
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
        Box::pin(async { Read::Missing })
    }

    fn session_has_capability<'a>(
        &'a self,
        _session_id: &'a str,
        _capability: &'a str,
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async { Read::Missing })
    }

    fn active_coordination_wait_count<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<u64>> {
        Box::pin(async move {
            assert!(
                !self.waits.forbid_reads,
                "unexpected coordination wait read"
            );
            if let Some(expected) = self.waits.session {
                assert_eq!(session_id, expected.to_string());
            }
            self.waits
                .coordination_count
                .map_or(Read::Unavailable, Read::Available)
        })
    }

    fn has_active_agent_wait<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<bool>> {
        Box::pin(async move {
            assert!(!self.waits.forbid_reads, "unexpected agent wait read");
            if let Some(expected) = self.waits.session {
                assert_eq!(session_id, expected.to_string());
            }
            Read::Available(self.waits.agent_wait)
        })
    }

    fn all_tasks_have_durable_stop_wait<'a>(
        &'a self,
        task_ids: &'a [&'a str],
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async move {
            assert!(!self.waits.forbid_reads, "unexpected task wait read");
            if let Some(expected) = self.waits.expected_task {
                assert_eq!(task_ids, &[expected]);
            }
            Read::Available(self.waits.task_wait)
        })
    }

    /// The tool cwd is a directory; every operation marker is missing.
    fn path_kinds<'a>(
        &'a self,
        cwd: Option<&'a str>,
        paths: &'a [&'a str],
    ) -> BoxFut<'a, Result<Vec<PathKind>, OwnershipReadError>> {
        let kind = if cwd.is_none() {
            PathKind::Dir
        } else {
            PathKind::Missing
        };
        Box::pin(async move { Ok(vec![kind; paths.len()]) })
    }

    fn live_path_owners<'a>(
        &'a self,
        _root: &'a str,
        _exclude_session_id: &'a str,
        paths: Option<&'a BTreeSet<String>>,
    ) -> BoxFut<'a, Result<PathOwners, OwnershipReadError>> {
        let held = paths.is_none_or(|paths| paths.contains("a.rs"));
        let owners = if held {
            PathOwners::from([(
                "a.rs".to_owned(),
                vec![ForeignPathOwner {
                    path: "a.rs".into(),
                    session_ref: "gobby#11".into(),
                    task_ref: "#11".into(),
                    owner_session_id: self.owner.clone(),
                    owner_task_id: Some("task-11".into()),
                    ledger_task_id: Some("task-11".into()),
                    edited_at: Some(10.0),
                }],
            )])
        } else {
            PathOwners::new()
        };
        Box::pin(async move { Ok(owners) })
    }

    fn operation_identity<'a>(
        &'a self,
        _root: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, OwnershipReadError>> {
        Box::pin(async { Ok(None) })
    }

    fn file_fingerprints<'a>(
        &'a self,
        _root: &'a str,
        _paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, BTreeMap<String, Read<Option<String>>>> {
        Box::pin(async { BTreeMap::new() })
    }

    fn resolve_edit_target<'a>(
        &'a self,
        raw: &'a str,
        _cwd: Option<&'a str>,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<(String, String)>, OwnershipReadError>> {
        let reply = Ok(Some((ROOT.to_owned(), raw.to_owned())));
        Box::pin(async move { reply })
    }

    fn git_backed_targets<'a>(
        &'a self,
        _root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Result<BTreeSet<String>, OwnershipReadError>> {
        Box::pin(async move { Ok(paths.clone()) })
    }

    fn claimed_task_carriers<'a>(
        &'a self,
        _session_id: &'a str,
        _root: &'a str,
        _paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Result<ClaimedTaskCarriers, OwnershipReadError>> {
        Box::pin(async { Ok(ClaimedTaskCarriers::default()) })
    }

    fn has_calls_in_flight<'a>(
        &'a self,
        _root: &'a str,
        _current_execution_id: Option<&'a str>,
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async { Read::Available(false) })
    }

    fn unclaimed_found_work_candidates<'a>(
        &'a self,
        _session_id: &'a str,
        _armed_after: OffsetDateTime,
    ) -> BoxFut<'a, Read<Vec<UnclaimedFoundWorkRow>>> {
        Box::pin(async { Read::Available(Vec::new()) })
    }

    fn found_work_assistant_row<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFut<'a, Read<FoundWorkAssistantRow>> {
        Box::pin(async { Read::Missing })
    }

    fn found_work_linked_tasks<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFut<'a, Read<Vec<FoundWorkLinkedTask>>> {
        Box::pin(async { Read::Available(Vec::new()) })
    }

    fn found_work_stop_session<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFut<'a, Read<StopSessionRow>> {
        Box::pin(async {
            if self.refuse_stop_metadata {
                Read::Available(StopSessionRow {
                    project_id: None,
                    created_at: OffsetDateTime::UNIX_EPOCH,
                })
            } else {
                Read::Missing
            }
        })
    }

    fn found_work_validation_settings(&self) -> BoxFut<'_, Read<ValidationDetectionConfig>> {
        Box::pin(async {
            if self.refuse_stop_metadata {
                Read::Available(ValidationDetectionConfig {
                    enabled: true,
                    builtin_matchers_enabled: true,
                    disabled_builtin_matcher_ids: Vec::new(),
                    recognized_wrappers: Vec::new(),
                    wrapper_rules: Vec::new(),
                    custom_matchers: Vec::new(),
                })
            } else {
                Read::Missing
            }
        })
    }

    fn found_work_project_metadata<'a>(
        &'a self,
        _project_path: &'a str,
    ) -> BoxFut<'a, Read<Map<String, Value>>> {
        Box::pin(async {
            if self.refuse_stop_metadata {
                Read::Unavailable
            } else {
                Read::Missing
            }
        })
    }

    fn found_work_transcript<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<(TranscriptScope, Box<dyn TranscriptEvidenceReads + Send>)>> {
        Box::pin(async move {
            if self.refuse_stop_metadata {
                let transcript: Box<dyn TranscriptEvidenceReads + Send> =
                    Box::new(UnreadTranscript);
                Read::Available((
                    TranscriptScope {
                        session: session_id.to_owned(),
                        transcript: "/fixture/transcript.jsonl".into(),
                        provider: "claude".into(),
                    },
                    transcript,
                ))
            } else {
                Read::Missing
            }
        })
    }

    fn confirm_found_work_shirk<'a>(
        &'a self,
        _message: &'a str,
        _user_prompt: &'a str,
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async { self.confirmation.map_or(Read::Missing, Read::Available) })
    }

    fn found_work_session_live<'a>(&'a self, _session_id: &'a str) -> BoxFut<'a, Read<bool>> {
        Box::pin(async { Read::Missing })
    }

    fn found_work_scratchpad_scope<'a>(
        &'a self,
        _project_path: Option<&'a str>,
        _paths: &'a [&'a str],
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async { Read::Missing })
    }
}

/// The owner's variables after one before-tool delivery of `git commit a.rs` at ROOT, with the
/// world's reads supplied to the delivery or not. None when no isolated database is available.
fn owner_after_delivery(caller: u128, owner: u128, supplied: bool) -> Option<Value> {
    let db = migrated_database()?;
    let caller = Uuid::from_u128(caller);
    let owner = Uuid::from_u128(owner);
    seed_step_fixture(db.url(), caller);
    let pool = fixture_pool(db.url());
    let driver = subject_with_store(
        vec![note_row()],
        Arc::new(Probe::default()),
        Arc::new(subject(Seams::default())),
        HubDriverStore::new(&pool),
    );
    let world = World {
        owner: owner.to_string(),
        confirmation: None,
        refuse_stop_metadata: false,
        waits: WaitFixture::default(),
    };
    let stored = fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
                 VALUES ($1::text::uuid, 'ownership-fixture', $2::text::uuid, 'codex',
                         $3::text::uuid, 2)",
                &[
                    &owner.to_string(),
                    &Uuid::from_u128(44).to_string(),
                    &Uuid::from_u128(45).to_string(),
                ],
            )
            .await
            .expect("seed the owner session");
        let variables = json!({
            "fixture_other": "kept",
            "session_dirty_files": ["a.rs", "b.rs"],
            "session_dirty_file_checkouts": {ROOT: ["a.rs", "b.rs"]},
            "task_live_edit_starts": {"t1": {ROOT: {"a.rs": 1, "b.rs": 2}}},
        });
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables, updated_at)
                 VALUES ($1::text::uuid, $2::text::jsonb, CURRENT_TIMESTAMP)",
                &[&owner.to_string(), &variables.to_string()],
            )
            .await
            .expect("seed the owner variables");

        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        let mut hook = event(SessionSource::Claude);
        hook.event_type = HookEventType::BeforeTool;
        hook.cwd = Some(ROOT.into());
        hook.data = json!({
            "tool_name": "Bash",
            "tool_input": {"command": "git commit a.rs"},
            "canonical_tool_kind": "write",
            "canonical_file_paths": ["a.rs"],
        })
        .as_object()
        .cloned()
        .expect("fixture data object");
        let mut admission = Admission(0);
        driver
            .evaluate(DriverInput {
                project: PassProject::Project(Uuid::from_u128(45)),
                ownership: supplied.then(|| DeliveryOwnership {
                    reads: &world,
                    project_path: ROOT.into(),
                }),
                ..input(&mut hook, Some(caller), &classes, &mut admission)
            })
            .await
            .expect("completed fixture delivery");

        client
            .query_one(
                "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
                &[&owner.to_string()],
            )
            .await
            .expect("read the owner row")
            .get::<_, String>(0)
    });
    Some(serde_json::from_str(&stored).expect("decode the owner row"))
}

/// eval_context.rs ownership_facts with the delivery's reads lent: the clean path a.rs held by
/// a live foreign owner is released from that owner's row (commit_guard.py:731-754).
#[test]
fn isolated_supplied_ownership_reads_release_a_clean_ledger_row() {
    let Some(owner) = owner_after_delivery(240, 241, true) else {
        return;
    };
    assert_eq!(
        owner,
        json!({
            "fixture_other": "kept",
            "session_dirty_files": ["b.rs"],
            "session_dirty_file_checkouts": {ROOT: ["b.rs"]},
            "task_live_edit_starts": {"t1": {ROOT: {"b.rs": 2}}},
        })
    );
}

/// Without the delivery's reads, neither ownership fact is computed and nothing is released.
#[test]
fn isolated_absent_ownership_reads_release_nothing() {
    let Some(owner) = owner_after_delivery(242, 243, false) else {
        return;
    };
    assert_eq!(
        owner,
        json!({
            "fixture_other": "kept",
            "session_dirty_files": ["a.rs", "b.rs"],
            "session_dirty_file_checkouts": {ROOT: ["a.rs", "b.rs"]},
            "task_live_edit_starts": {"t1": {ROOT: {"a.rs": 1, "b.rs": 2}}},
        })
    );
}

const NODE: Uuid = Uuid::from_u128(0x0c0_0103);
const NODE_ROOT: &str = "/synthetic/node";
const TOOL_DIR: &str = "/synthetic/node/tool-dir";

/// A node that answers every path as a directory resolving to itself and every git read with
/// exit 1, recording each path it is asked about.
#[derive(Clone, Default)]
struct RecordingNode(Arc<Mutex<Vec<String>>>);

impl NodeCheckoutBackend for RecordingNode {
    fn read(&mut self, _machine: Uuid, request: NodeRequest) -> Result<NodeReply, NodeReadError> {
        match request {
            NodeRequest::Files { paths, .. } => {
                self.0
                    .lock()
                    .expect("fixture asked")
                    .extend(paths.iter().cloned());
                let files = paths
                    .into_iter()
                    .map(|path| PathFact {
                        resolved: path.clone(),
                        path,
                        kind: PathKind::Dir,
                        checkout_root: None,
                        git_common_dir: None,
                        project_root: None,
                        project_id: None,
                        data: None,
                        truncated: false,
                    })
                    .collect();
                Ok(NodeReply::Files(CheckoutFacts {
                    root: NODE_ROOT.into(),
                    project_id: String::new(),
                    home: "/synthetic/home".into(),
                    temp_dir: "/synthetic/tmp".into(),
                    files,
                }))
            }
            NodeRequest::Git { .. } => Ok(NodeReply::Git(NodeGitResult {
                exit_code: Some(1),
                timed_out: false,
                stdout: Vec::new(),
                stderr: String::new(),
                truncated: false,
            })),
        }
    }
}

/// A Bash call whose tool input names TOOL_DIR as its working directory.
fn tool_event(event_type: HookEventType) -> HookEvent {
    let mut hook = event(SessionSource::Claude);
    hook.event_type = event_type;
    hook.data = json!({
        "tool_name": "Bash",
        "tool_input": {"command": "true", "workdir": TOOL_DIR},
    })
    .as_object()
    .cloned()
    .expect("fixture data object");
    hook
}

/// One node delivery of `hook` with the world's reads supplied for `project_path`, or not
/// supplied: the delivery's error, if any, and every path the node was asked about.
async fn node_delivery(
    mut hook: HookEvent,
    session: Option<Uuid>,
    project_path: Option<&str>,
) -> (Option<DriverError>, Vec<String>) {
    let probe = Arc::new(Probe::default());
    let node = RecordingNode::default();
    let asked = Arc::clone(&node.0);
    let driver = subject_with_store(
        vec![note_row()],
        Arc::clone(&probe),
        Arc::new(subject(Seams::default())),
        ProbeStore(probe),
    )
    .with_node_checkout(move || Box::new(node.clone()));
    let world = World {
        owner: Uuid::from_u128(0x0c0_0104).to_string(),
        confirmation: None,
        refuse_stop_metadata: false,
        waits: WaitFixture::default(),
    };
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut admission = Admission(0);
    let result = driver
        .evaluate(DriverInput {
            project: PassProject::Project(Uuid::from_u128(45)),
            checkout_origin: EpochScope::Remote(NODE),
            ownership: project_path.map(|project_path| DeliveryOwnership {
                reads: &world,
                project_path: project_path.into(),
            }),
            ..input(&mut hook, session, &classes, &mut admission)
        })
        .await;
    let asked = asked.lock().expect("fixture asked").clone();
    (result.err(), asked)
}

/// hooks.py:585-617: the tool directory is resolved only inside the ownership facts, which open
/// for a before-tool event with a session, a project and a project path. On a node delivery
/// that those gates refuse, supplied reads ask the node nothing that absent reads do not.
#[tokio::test]
async fn gated_out_node_delivery_leaves_the_tool_directory_unresolved() {
    let caller = Uuid::from_u128(0x0c0_0105);
    for (event_type, session, project_path) in [
        (HookEventType::Stop, Some(caller), NODE_ROOT),
        (HookEventType::BeforeTool, None, NODE_ROOT),
        (HookEventType::BeforeTool, Some(caller), ""),
    ] {
        let case = format!("{event_type:?}, session {session:?}, project path {project_path:?}");
        let absent = node_delivery(tool_event(event_type), session, None).await;
        let supplied = node_delivery(tool_event(event_type), session, Some(project_path)).await;
        assert_eq!(absent.0, None, "{case}");
        assert_eq!(supplied, absent, "{case}");
    }
}

/// With the gates open, supplied reads resolve the tool directory on the delivering node
/// (task_claim_state.py:25-42), and absent reads leave it unasked.
#[tokio::test]
async fn gated_in_node_delivery_resolves_the_tool_directory() {
    let caller = Some(Uuid::from_u128(0x0c0_0106));
    let absent = node_delivery(tool_event(HookEventType::BeforeTool), caller, None).await;
    let supplied = node_delivery(
        tool_event(HookEventType::BeforeTool),
        caller,
        Some(NODE_ROOT),
    )
    .await;
    assert_eq!(absent.0, None);
    assert_eq!(supplied.0, None);
    assert!(!absent.1.iter().any(|path| path == TOOL_DIR));
    assert!(supplied.1.iter().any(|path| path == TOOL_DIR));
}
