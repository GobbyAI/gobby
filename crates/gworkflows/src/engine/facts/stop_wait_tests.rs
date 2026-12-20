use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::Duration;

use gobby_core::git_child::{GitChildError, GitOutput};
use gobby_core::route_family::BoxFut;
use gobby_runtime::classifier::ValidationDetectionConfig;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{FactReads, StopWaitFacts, stop_wait_facts};
use crate::engine::facts::reads::{
    ClaimedTaskCarriers, FoundWorkAssistantRow, FoundWorkLinkedTask, OwnershipReadError,
    PathOwners, StopSessionRow, UnclaimedFoundWorkRow,
};
use crate::engine::observers::Read;
use crate::engine::{CheckoutChanges, git_changed_paths, git_conflicted_paths};
use crate::evidence::{TranscriptEvidenceReads, TranscriptScope};
use crate::seams::PathKind;

#[derive(Deserialize)]
struct Case {
    name: String,
    is_turn_end: bool,
    session_id: String,
    variables: Map<String, Value>,
    coordination_wait_count: Option<u64>,
    agent_wait: Option<bool>,
    task_wait: Option<bool>,
    answer: StopWaitFacts,
    reads: Vec<Value>,
}

struct FakeReads<'a> {
    case: &'a Case,
    calls: Mutex<Vec<Value>>,
}

impl FactReads for FakeReads<'_> {
    fn checkout_root<'a>(&'a self, _raw: &'a str) -> BoxFut<'a, Read<String>> {
        Box::pin(async { panic!("stop wait facts must not read checkout roots") })
    }

    fn worktree_branch_owner<'a>(
        &'a self,
        _project_id: &'a str,
        _branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        Box::pin(async { panic!("stop wait facts must not read worktree owners") })
    }

    fn clone_branch_owner<'a>(
        &'a self,
        _project_id: &'a str,
        _branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        Box::pin(async { panic!("stop wait facts must not read clone owners") })
    }

    fn git<'a>(
        &'a self,
        _cwd: &'a str,
        _args: &'a [&'a str],
        _timeout: Duration,
    ) -> BoxFut<'a, Result<GitOutput, GitChildError>> {
        Box::pin(async { panic!("stop wait facts must not call Git") })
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
        Box::pin(async { panic!("stop wait facts must not read main checkout targets") })
    }

    fn session_has_capability<'a>(
        &'a self,
        _session_id: &'a str,
        _capability: &'a str,
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async { panic!("stop wait facts must not read capabilities") })
    }

    fn active_coordination_wait_count<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<u64>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(json!(["coordination", session_id]));
            self.case
                .coordination_wait_count
                .map_or(Read::Unavailable, Read::Available)
        })
    }

    fn has_active_agent_wait<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<bool>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(json!(["agent", session_id]));
            self.case
                .agent_wait
                .map_or(Read::Unavailable, Read::Available)
        })
    }

    fn all_tasks_have_durable_stop_wait<'a>(
        &'a self,
        task_ids: &'a [&'a str],
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(json!(["tasks", task_ids]));
            self.case
                .task_wait
                .map_or(Read::Unavailable, Read::Available)
        })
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
async fn stop_wait_facts_match_python() {
    let fixture = include_str!("../../../tests/fixtures/rule_1h_facts/stop_wait.jsonl");
    let mut compared = 0;
    for line in fixture.lines() {
        let case: Case = serde_json::from_str(line).expect("valid stop-wait row");
        let reads = FakeReads {
            case: &case,
            calls: Mutex::new(Vec::new()),
        };
        let result =
            stop_wait_facts(&reads, case.is_turn_end, &case.session_id, &case.variables).await;
        assert_eq!(
            (result, reads.calls.into_inner().unwrap()),
            (case.answer, case.reads),
            "{}",
            case.name,
        );
        compared += 1;
    }
    assert_eq!(compared, 20);
}
