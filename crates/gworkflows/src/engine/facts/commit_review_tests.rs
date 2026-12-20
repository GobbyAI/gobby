use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use gobby_core::git_child::{GitChildError, GitExit, GitOutput};
use gobby_core::route_family::BoxFut;
use gobby_runtime::classifier::ValidationDetectionConfig;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{CommitReviewInput, CommitReviewScope, FactReads, inspect_commit_review_scope};
use crate::engine::facts::reads::{
    ClaimedTaskCarriers, FoundWorkAssistantRow, FoundWorkLinkedTask, OwnershipReadError,
    PathOwners, StopSessionRow, UnclaimedFoundWorkRow,
};
use crate::engine::observers::Read;
use crate::engine::{CheckoutChanges, git_changed_paths, git_conflicted_paths};
use crate::evidence::{TranscriptEvidenceReads, TranscriptScope};
use crate::seams::PathKind;

const ROOT: &str = "/checkouts/task";
const MAIN: &str = "/checkouts/main";
const SESSION: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const PROJECT: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const COVERAGE: &str = ".gobby/plans/coverage/current.yaml";
const STAGED_DIFF: &[&str] = &[
    "diff",
    "--name-only",
    "--no-renames",
    "--no-relative",
    "--ignore-submodules=none",
    "-z",
    "--cached",
];
const TOPLEVEL: &[&str] = &["rev-parse", "--show-toplevel"];
const COMMON_DIR: &[&str] = &["rev-parse", "--path-format=absolute", "--git-common-dir"];

#[derive(Deserialize)]
struct Input {
    command: Value,
    cwd: Option<String>,
    project_path: String,
    project_id: Option<String>,
    session_id: Option<String>,
    variables: Option<Map<String, Value>>,
    integration_branch: Option<String>,
    base_merge: bool,
}

impl Input {
    fn borrowed(&self) -> CommitReviewInput<'_> {
        CommitReviewInput {
            command: &self.command,
            cwd: self.cwd.as_deref(),
            project_path: &self.project_path,
            project_id: self.project_id.as_deref(),
            session_id: self.session_id.as_deref(),
            variables: self.variables.as_ref(),
            integration_branch: self.integration_branch.as_deref(),
            base_merge: self.base_merge,
        }
    }
}

#[derive(Debug, Deserialize, PartialEq)]
struct GitCall {
    cwd: String,
    args: Vec<String>,
    timeout: f64,
}

impl GitCall {
    fn new(cwd: &str, args: &[&str], timeout: Duration) -> Self {
        Self {
            cwd: cwd.into(),
            args: args.iter().map(|arg| (*arg).into()).collect(),
            timeout: timeout.as_secs_f64(),
        }
    }
}

#[derive(Deserialize)]
struct GitReply {
    cwd: String,
    args: Vec<String>,
    #[serde(default)]
    stdout: String,
    stdout_hex: Option<String>,
    #[serde(default)]
    unavailable: bool,
}

impl GitReply {
    fn success(cwd: &str, args: &[&str], stdout: String) -> Self {
        Self {
            cwd: cwd.into(),
            args: args.iter().map(|arg| (*arg).into()).collect(),
            stdout,
            stdout_hex: None,
            unavailable: false,
        }
    }

    fn response(self) -> GitOutput {
        if self.unavailable {
            return GitOutput {
                status: GitExit::Code(1),
                stdout: Vec::new(),
                stderr: b"scripted failure".to_vec(),
            };
        }
        let stdout = if let Some(hex) = self.stdout_hex {
            let (pairs, rest) = hex.as_bytes().as_chunks::<2>();
            assert!(rest.is_empty(), "whole bytes in Git fixture");
            pairs
                .iter()
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect()
        } else {
            self.stdout.into_bytes()
        };
        GitOutput {
            status: GitExit::Code(0),
            stdout,
            stderr: Vec::new(),
        }
    }
}

#[derive(Deserialize)]
struct Case {
    name: String,
    input: Input,
    git_replies: Vec<GitReply>,
    git_calls: Vec<GitCall>,
    answer: CommitReviewScope,
    main_checkout: Option<(String, String)>,
    #[serde(default)]
    main_unavailable: bool,
    #[serde(default)]
    plan_capability: bool,
    #[serde(default)]
    path_aliases: BTreeMap<String, String>,
}

struct FakeReads {
    git_replies: Mutex<VecDeque<GitReply>>,
    git_calls: Mutex<Vec<GitCall>>,
    main_checkout: Read<(String, String)>,
    plan_capability: Read<bool>,
    path_aliases: BTreeMap<String, String>,
    unavailable_roots: BTreeSet<String>,
    project_id: Option<String>,
    session_id: Option<String>,
}

impl FactReads for FakeReads {
    fn checkout_root<'a>(&'a self, raw: &'a str) -> BoxFut<'a, Read<String>> {
        Box::pin(async move {
            if self.unavailable_roots.contains(raw) {
                Read::Unavailable
            } else if raw.starts_with('/') {
                Read::Available(
                    self.path_aliases
                        .get(raw)
                        .cloned()
                        .unwrap_or_else(|| raw.into()),
                )
            } else {
                Read::Missing
            }
        })
    }

    fn worktree_branch_owner<'a>(
        &'a self,
        _project_id: &'a str,
        _branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        Box::pin(async { panic!("commit review must not read worktree branch ownership") })
    }

    fn clone_branch_owner<'a>(
        &'a self,
        _project_id: &'a str,
        _branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        Box::pin(async { panic!("commit review must not read clone branch ownership") })
    }

    fn git<'a>(
        &'a self,
        cwd: &'a str,
        args: &'a [&'a str],
        timeout: Duration,
    ) -> BoxFut<'a, Result<GitOutput, GitChildError>> {
        Box::pin(async move {
            let call = GitCall::new(cwd, args, timeout);
            let mut replies = self.git_replies.lock().unwrap();
            let reply = replies
                .pop_front()
                .unwrap_or_else(|| panic!("unexpected Git read {call:?}"));
            assert_eq!((&reply.cwd, &reply.args), (&call.cwd, &call.args));
            self.git_calls.lock().unwrap().push(call);
            Ok(reply.response())
        })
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
        Box::pin(async move {
            assert_eq!(Some(project_id), self.project_id.as_deref());
            self.main_checkout.clone()
        })
    }

    fn session_has_capability<'a>(
        &'a self,
        session_id: &'a str,
        capability: &'a str,
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async move {
            assert_eq!(Some(session_id), self.session_id.as_deref());
            assert_eq!(capability, "commit_plan_artifacts_without_review");
            self.plan_capability.clone()
        })
    }

    fn active_coordination_wait_count<'a>(&'a self, _session_id: &'a str) -> BoxFut<'a, Read<u64>> {
        Box::pin(async { panic!("these facts must not read coordination waits") })
    }

    fn has_active_agent_wait<'a>(&'a self, _session_id: &'a str) -> BoxFut<'a, Read<bool>> {
        Box::pin(async { panic!("these facts must not read agent waits") })
    }

    fn all_tasks_have_durable_stop_wait<'a>(
        &'a self,
        _task_ids: &'a [&'a str],
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async { panic!("these facts must not read task waits") })
    }

    fn path_kinds<'a>(
        &'a self,
        _cwd: Option<&'a str>,
        _paths: &'a [&'a str],
    ) -> BoxFut<'a, Result<Vec<PathKind>, OwnershipReadError>> {
        Box::pin(async { panic!("these facts must not read ownership path kinds") })
    }

    fn live_path_owners<'a>(
        &'a self,
        _root: &'a str,
        _exclude_session_id: &'a str,
        _paths: Option<&'a BTreeSet<String>>,
    ) -> BoxFut<'a, Result<PathOwners, OwnershipReadError>> {
        Box::pin(async { panic!("these facts must not read live path owners") })
    }

    fn operation_identity<'a>(
        &'a self,
        _root: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, OwnershipReadError>> {
        Box::pin(async { panic!("these facts must not read operation identity") })
    }

    fn file_fingerprints<'a>(
        &'a self,
        _root: &'a str,
        _paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, BTreeMap<String, Read<Option<String>>>> {
        Box::pin(async { panic!("these facts must not read file fingerprints") })
    }

    fn resolve_edit_target<'a>(
        &'a self,
        _raw: &'a str,
        _cwd: Option<&'a str>,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<(String, String)>, OwnershipReadError>> {
        panic!("these facts must not resolve edit targets")
    }

    fn git_backed_targets<'a>(
        &'a self,
        _root: &'a str,
        _paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Result<BTreeSet<String>, OwnershipReadError>> {
        panic!("these facts must not inspect Git backing")
    }

    fn claimed_task_carriers<'a>(
        &'a self,
        _session_id: &'a str,
        _root: &'a str,
        _paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Result<ClaimedTaskCarriers, OwnershipReadError>> {
        panic!("these facts must not read claim carriers")
    }

    fn has_calls_in_flight<'a>(
        &'a self,
        _root: &'a str,
        _current_execution_id: Option<&'a str>,
    ) -> BoxFut<'a, Read<bool>> {
        panic!("these facts must not inspect calls in flight")
    }

    fn unclaimed_found_work_candidates<'a>(
        &'a self,
        _session_id: &'a str,
        _armed_after: time::OffsetDateTime,
    ) -> BoxFut<'a, Read<Vec<UnclaimedFoundWorkRow>>> {
        panic!("these facts must not read unclaimed found-work candidates")
    }

    fn found_work_assistant_row<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFut<'a, Read<FoundWorkAssistantRow>> {
        panic!("these facts must not read found-work assistant text")
    }

    fn found_work_linked_tasks<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFut<'a, Read<Vec<FoundWorkLinkedTask>>> {
        panic!("these facts must not read found-work task links")
    }

    fn found_work_stop_session<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFut<'a, Read<StopSessionRow>> {
        panic!("unexpected stop session read")
    }

    fn found_work_validation_settings(&self) -> BoxFut<'_, Read<ValidationDetectionConfig>> {
        panic!("unexpected stop validation settings read")
    }

    fn found_work_project_metadata<'a>(
        &'a self,
        _project_path: &'a str,
    ) -> BoxFut<'a, Read<Map<String, Value>>> {
        panic!("unexpected stop project metadata read")
    }

    fn found_work_transcript<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFut<'a, Read<(TranscriptScope, Box<dyn TranscriptEvidenceReads + Send>)>> {
        panic!("unexpected stop transcript read")
    }

    fn confirm_found_work_shirk<'a>(
        &'a self,
        _message: &'a str,
        _user_prompt: &'a str,
    ) -> BoxFut<'a, Read<bool>> {
        panic!("these facts must not request found-work confirmation")
    }

    fn found_work_session_live<'a>(&'a self, _session_id: &'a str) -> BoxFut<'a, Read<bool>> {
        panic!("these facts must not read found-work session liveness")
    }

    fn found_work_scratchpad_scope<'a>(
        &'a self,
        _project_path: Option<&'a str>,
        _paths: &'a [&'a str],
    ) -> BoxFut<'a, Read<bool>> {
        panic!("these facts must not read found-work scratchpad scope")
    }
}

#[tokio::test]
async fn inspect_commit_review_scope_matches_python() {
    let fixture = include_str!("../../../tests/fixtures/rule_1h_facts/commit_review.jsonl");
    let mut compared = 0;
    for line in fixture.lines() {
        let case: Case = serde_json::from_str(line).expect("valid commit review row");
        let main_checkout = if case.main_unavailable {
            Read::Unavailable
        } else {
            case.main_checkout.map_or(Read::Missing, Read::Available)
        };
        let reads = FakeReads {
            git_replies: Mutex::new(case.git_replies.into()),
            git_calls: Mutex::new(Vec::new()),
            main_checkout,
            plan_capability: Read::Available(case.plan_capability),
            path_aliases: case.path_aliases,
            unavailable_roots: BTreeSet::new(),
            project_id: case.input.project_id.clone(),
            session_id: case.input.session_id.clone(),
        };
        let result = inspect_commit_review_scope(&reads, case.input.borrowed()).await;
        assert_eq!(
            (result, reads.git_calls.into_inner().unwrap()),
            (case.answer, case.git_calls),
            "{}",
            case.name
        );
        assert!(
            reads.git_replies.into_inner().unwrap().is_empty(),
            "{}",
            case.name
        );
        compared += 1;
    }
    assert_eq!(compared, 62);
}

fn coverage_failure() -> (Input, FakeReads, CommitReviewScope) {
    let input = Input {
        command: json!("git commit"),
        cwd: Some(ROOT.into()),
        project_path: ROOT.into(),
        project_id: Some(PROJECT.into()),
        session_id: Some(SESSION.into()),
        variables: Some(Map::from_iter([(
            "session_dirty_files".into(),
            json!([COVERAGE]),
        )])),
        integration_branch: None,
        base_merge: false,
    };
    let reads = FakeReads {
        git_replies: Mutex::new(VecDeque::from([
            GitReply::success(ROOT, STAGED_DIFF, format!("{COVERAGE}\0")),
            GitReply::success(ROOT, TOPLEVEL, format!("{ROOT}\n")),
        ])),
        git_calls: Mutex::new(Vec::new()),
        main_checkout: Read::Missing,
        plan_capability: Read::Available(true),
        path_aliases: BTreeMap::new(),
        unavailable_roots: BTreeSet::new(),
        project_id: Some(PROJECT.into()),
        session_id: Some(SESSION.into()),
    };
    let expected = CommitReviewScope {
        has_reviewable_paths: true,
        session_owned_reviewable_paths: Some(vec![COVERAGE.into()]),
        records_only_plan_paths: true,
    };
    (input, reads, expected)
}

#[tokio::test]
async fn unavailable_capability_keeps_plan_artifact_reviewable() {
    let (input, mut reads, expected) = coverage_failure();
    reads.plan_capability = Read::Unavailable;
    assert_eq!(
        inspect_commit_review_scope(&reads, input.borrowed()).await,
        expected
    );
}

#[tokio::test]
async fn unavailable_plan_path_keeps_plan_artifact_reviewable() {
    let (input, mut reads, expected) = coverage_failure();
    reads.unavailable_roots.insert(format!("{ROOT}/{COVERAGE}"));
    assert_eq!(
        inspect_commit_review_scope(&reads, input.borrowed()).await,
        expected
    );
}

#[tokio::test]
async fn unavailable_common_path_keeps_fast_forward_gated() {
    let (mut input, mut reads, _) = coverage_failure();
    input.command = json!("git merge --ff-only topic");
    *reads.git_replies.get_mut().unwrap() = VecDeque::from([GitReply::success(
        ROOT,
        COMMON_DIR,
        format!("{MAIN}/.git\n"),
    )]);
    reads.main_checkout = Read::Available((MAIN.into(), "integration".into()));
    reads.unavailable_roots.insert(MAIN.into());
    let result = inspect_commit_review_scope(&reads, input.borrowed()).await;
    assert_eq!(
        (result, reads.git_calls.into_inner().unwrap()),
        (
            CommitReviewScope {
                has_reviewable_paths: true,
                session_owned_reviewable_paths: None,
                records_only_plan_paths: false,
            },
            vec![GitCall::new(ROOT, COMMON_DIR, Duration::from_secs(10))],
        ),
    );
}

#[tokio::test]
async fn non_utf8_checkout_root_keeps_owned_paths_unknown() {
    let (mut input, mut reads, _) = coverage_failure();
    input.session_id = None;
    input.variables = Some(Map::from_iter([(
        "session_dirty_files".into(),
        json!(["mine.rs"]),
    )]));
    let mut root = GitReply::success(ROOT, TOPLEVEL, String::new());
    root.stdout_hex = Some("2f636865636b6f7574732fff0a".into());
    *reads.git_replies.get_mut().unwrap() = VecDeque::from([
        GitReply::success(ROOT, STAGED_DIFF, "mine.rs\0".into()),
        root,
    ]);
    let result = inspect_commit_review_scope(&reads, input.borrowed()).await;
    assert_eq!(
        (result, reads.git_calls.into_inner().unwrap()),
        (
            CommitReviewScope {
                has_reviewable_paths: true,
                session_owned_reviewable_paths: None,
                records_only_plan_paths: false,
            },
            vec![
                GitCall::new(ROOT, STAGED_DIFF, Duration::from_secs(10)),
                GitCall::new(ROOT, TOPLEVEL, Duration::from_secs(5)),
            ],
        ),
    );
}
