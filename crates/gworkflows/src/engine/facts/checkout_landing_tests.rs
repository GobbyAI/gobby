use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::Duration;

use gobby_core::git_child::{GitChildError, GitOutput};
use gobby_core::route_family::BoxFut;
use gobby_runtime::classifier::ValidationDetectionConfig;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{FactReads, is_foreign_landing_merge, session_dirty_file_set_for_checkout};
use crate::engine::facts::reads::{
    ClaimedTaskCarriers, FoundWorkAssistantRow, FoundWorkLinkedTask, OwnershipReadError,
    PathOwners, StopSessionRow, UnclaimedFoundWorkRow,
};
use crate::engine::observers::Read;
use crate::engine::{CheckoutChanges, git_changed_paths, git_conflicted_paths};
use crate::evidence::{TranscriptEvidenceReads, TranscriptScope};
use crate::seams::PathKind;

type Lookup = (String, String, String);

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Case {
    Checkout(CheckoutCase),
    Landing(LandingCase),
}

#[derive(Deserialize)]
struct CheckoutCase {
    name: String,
    variables: Map<String, Value>,
    project_path: String,
    paths: BTreeSet<String>,
    root_reads: Vec<Option<String>>,
}

#[derive(Deserialize)]
struct LandingCase {
    name: String,
    command: Value,
    project_id: String,
    session_id: String,
    worktrees: BTreeMap<String, BranchRow>,
    clones: BTreeMap<String, BranchRow>,
    foreign_landing: bool,
    lookups: Vec<Lookup>,
}

#[derive(Deserialize)]
struct BranchRow {
    owner: Option<String>,
    #[serde(default)]
    error: bool,
}

#[derive(Default)]
struct FakeReads {
    worktrees: BTreeMap<String, BranchRow>,
    clones: BTreeMap<String, BranchRow>,
    root_reads: Mutex<Vec<Option<String>>>,
    lookups: Mutex<Vec<Lookup>>,
}

impl FakeReads {
    fn branch_owner(
        &self,
        kind: &str,
        rows: &BTreeMap<String, BranchRow>,
        project_id: &str,
        branch: &str,
    ) -> Read<Option<String>> {
        self.lookups
            .lock()
            .unwrap()
            .push((kind.into(), project_id.into(), branch.into()));
        match rows.get(branch) {
            Some(row) if row.error => Read::Unavailable,
            Some(row) => Read::Available(row.owner.clone()),
            None => Read::Missing,
        }
    }
}

impl FactReads for FakeReads {
    fn checkout_root<'a>(&'a self, raw: &'a str) -> BoxFut<'a, Read<String>> {
        Box::pin(async move {
            let result: Read<String> = match raw {
                "/checkouts/link" => Read::Available("/checkouts/main".into()),
                "/checkouts/unavailable" => Read::Unavailable,
                root if root.starts_with('/') => Read::Available(root.into()),
                _ => Read::Missing,
            };
            let resolved = match &result {
                Read::Available(root) => Some(root.clone()),
                Read::Missing | Read::Unavailable => None,
            };
            self.root_reads.lock().unwrap().push(resolved);
            result
        })
    }

    fn worktree_branch_owner<'a>(
        &'a self,
        project_id: &'a str,
        branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        Box::pin(async move { self.branch_owner("worktree", &self.worktrees, project_id, branch) })
    }

    fn clone_branch_owner<'a>(
        &'a self,
        project_id: &'a str,
        branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        Box::pin(async move { self.branch_owner("clone", &self.clones, project_id, branch) })
    }

    fn git<'a>(
        &'a self,
        _cwd: &'a str,
        _args: &'a [&'a str],
        _timeout: Duration,
    ) -> BoxFut<'a, Result<GitOutput, GitChildError>> {
        Box::pin(async { panic!("checkout and landing facts must not run Git") })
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
        Box::pin(async { panic!("checkout and landing facts must not read the main checkout") })
    }

    fn session_has_capability<'a>(
        &'a self,
        _session_id: &'a str,
        _capability: &'a str,
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async { panic!("checkout and landing facts must not read capabilities") })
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

fn cases() -> impl Iterator<Item = Case> {
    include_str!("../../../tests/fixtures/rule_1h_facts/checkout_and_landing.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid checkout or landing row"))
}

#[tokio::test]
async fn session_dirty_file_set_for_checkout_matches_python() {
    let mut compared = 0;
    for case in cases() {
        let Case::Checkout(case) = case else { continue };
        let reads = FakeReads::default();
        let paths =
            session_dirty_file_set_for_checkout(&reads, &case.variables, &case.project_path).await;
        assert_eq!(
            (paths, reads.root_reads.into_inner().unwrap()),
            (Some(case.paths), case.root_reads),
            "{}",
            case.name
        );
        compared += 1;
    }
    assert_eq!(compared, 9);
}

#[tokio::test]
async fn is_foreign_landing_merge_matches_python() {
    let mut compared = 0;
    for case in cases() {
        let Case::Landing(case) = case else { continue };
        let reads = FakeReads {
            worktrees: case.worktrees,
            clones: case.clones,
            ..FakeReads::default()
        };
        let foreign =
            is_foreign_landing_merge(&reads, &case.command, &case.session_id, &case.project_id)
                .await;
        assert_eq!(
            (foreign, reads.lookups.into_inner().unwrap()),
            (case.foreign_landing, case.lookups),
            "{}",
            case.name
        );
        compared += 1;
    }
    assert_eq!(compared, 35);
}

#[tokio::test]
async fn session_dirty_file_set_for_checkout_returns_none_on_read_error() {
    let reads = FakeReads::default();
    let variables = Map::from_iter([
        ("session_dirty_files".into(), json!(["src/main.rs"])),
        (
            "session_dirty_file_checkouts".into(),
            json!({"/checkouts/main": ["src/main.rs"]}),
        ),
    ]);
    let paths =
        session_dirty_file_set_for_checkout(&reads, &variables, "/checkouts/unavailable").await;
    assert_eq!(
        (paths, reads.root_reads.into_inner().unwrap()),
        (None, vec![None]),
        "unavailable_checkout"
    );
}
