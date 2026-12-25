use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Cursor;
use std::sync::Mutex;
use std::time::Duration;

use gobby_core::git_child::{GitChildError, GitExit, GitOutput};
use gobby_core::route_family::BoxFut;
use gobby_runtime::classifier::ValidationDetectionConfig;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use time::{OffsetDateTime, UtcOffset};

use super::super::FactReads;
use super::super::reads::{
    ClaimedTaskCarriers, FoundWorkAssistantRow, FoundWorkLinkedTask, OwnershipReadError,
    PathOwners, StopSessionRow, UnclaimedFoundWorkRow,
};
use crate::engine::observers::{Read, arm_time};
use crate::engine::{CheckoutChanges, git_changed_paths, git_conflicted_paths};
use crate::evidence::{
    EvidenceReadUnavailable, ReverseRequest, SuffixRequest, TranscriptEvidenceReads,
    TranscriptHandle, TranscriptScope,
};
use crate::seams::PathKind;

#[path = "ownership_evidence_tests.rs"]
mod ownership_evidence_tests;

#[derive(Deserialize)]
pub(in crate::engine::facts) struct Step {
    pub(in crate::engine::facts) call: Value,
    reply: Value,
}

pub(in crate::engine::facts) struct FakeReads<'a> {
    pub(in crate::engine::facts) name: &'a str,
    pub(in crate::engine::facts) steps: Mutex<VecDeque<Step>>,
    local: Option<ownership_evidence_tests::LocalReads>,
}

impl<'a> FakeReads<'a> {
    pub(in crate::engine::facts) fn scripted(name: &'a str, steps: VecDeque<Step>) -> Self {
        Self {
            name,
            steps: Mutex::new(steps),
            local: None,
        }
    }

    fn next(&self, call: Value) -> Value {
        let Step {
            call: expected,
            reply,
        } = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| panic!("{}: unexpected read {call}", self.name));
        assert_eq!(call, expected, "{}: ordered outside read", self.name);
        reply
    }
}

fn ownership_error(reply: &Value) -> Result<(), OwnershipReadError> {
    match reply.get("error").and_then(Value::as_str) {
        Some("workflow evaluation timeout") => Err(OwnershipReadError::TimedOut),
        Some("database ownership inspection failed") => Err(OwnershipReadError::Database),
        Some(detail) => Err(OwnershipReadError::Unavailable(detail.into())),
        None => Ok(()),
    }
}

fn git_reply(reply: &Value) -> Result<GitOutput, GitChildError> {
    match reply.get("error").and_then(Value::as_str) {
        Some("timeout") => return Err(GitChildError::TimedOut),
        Some("failed") => return Err(GitChildError::SpawnFailed),
        Some(s) => panic!("unknown Git error {s}"),
        None => {}
    }
    let stdout = if let Some(hex) = reply.get("hex").and_then(Value::as_str) {
        let (pairs, rest) = hex.as_bytes().as_chunks::<2>();
        assert!(rest.is_empty(), "whole bytes in Git fixture");
        pairs
            .iter()
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    } else {
        reply["stdout"]
            .as_str()
            .unwrap_or_default()
            .as_bytes()
            .to_vec()
    };
    let code = reply["code"]
        .as_i64()
        .map_or(0, |code| i32::try_from(code).expect("Git exit code"));
    Ok(GitOutput {
        status: GitExit::Code(code),
        stdout,
        stderr: reply["stderr"]
            .as_str()
            .unwrap_or_default()
            .as_bytes()
            .to_vec(),
    })
}

impl FactReads for FakeReads<'_> {
    fn checkout_root<'a>(&'a self, raw: &'a str) -> BoxFut<'a, Read<String>> {
        Box::pin(async move {
            let reply = self.next(json!(["checkout", raw]));
            match reply {
                Value::String(root) => Read::Available(root),
                Value::Null => Read::Missing,
                _ if reply["unavailable"] == true => Read::Unavailable,
                _ => panic!("invalid checkout reply {reply}"),
            }
        })
    }

    fn worktree_branch_owner<'a>(
        &'a self,
        _project_id: &'a str,
        _branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        Box::pin(async { panic!("staged ownership must not read worktree branch owners") })
    }

    fn clone_branch_owner<'a>(
        &'a self,
        _project_id: &'a str,
        _branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>> {
        Box::pin(async { panic!("staged ownership must not read clone branch owners") })
    }

    fn git<'a>(
        &'a self,
        cwd: &'a str,
        args: &'a [&'a str],
        timeout: Duration,
    ) -> BoxFut<'a, Result<GitOutput, GitChildError>> {
        Box::pin(async move {
            if let Some(local) = &self.local {
                return local.git(cwd, args, timeout);
            }
            assert_eq!(timeout.subsec_nanos(), 0, "whole-second Git deadline");
            git_reply(&self.next(json!(["git", cwd, args, timeout.as_secs()])))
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
        _project_id: &'a str,
    ) -> BoxFut<'a, Read<(String, String)>> {
        Box::pin(async { panic!("staged ownership must not read main checkout targets") })
    }

    fn session_has_capability<'a>(
        &'a self,
        _session_id: &'a str,
        _capability: &'a str,
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async { panic!("staged ownership must not read capabilities") })
    }

    fn active_coordination_wait_count<'a>(&'a self, _session_id: &'a str) -> BoxFut<'a, Read<u64>> {
        Box::pin(async { panic!("staged ownership must not read coordination waits") })
    }

    fn has_active_agent_wait<'a>(&'a self, _session_id: &'a str) -> BoxFut<'a, Read<bool>> {
        Box::pin(async { panic!("staged ownership must not read agent waits") })
    }

    fn all_tasks_have_durable_stop_wait<'a>(
        &'a self,
        _task_ids: &'a [&'a str],
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async { panic!("staged ownership must not read task waits") })
    }

    fn path_kinds<'a>(
        &'a self,
        cwd: Option<&'a str>,
        paths: &'a [&'a str],
    ) -> BoxFut<'a, Result<Vec<PathKind>, OwnershipReadError>> {
        Box::pin(async move {
            if let Some(local) = &self.local {
                return local.path_kinds(cwd.expect("rooted inspection"), paths);
            }
            let reply = self.next(json!(["kinds", cwd, paths]));
            ownership_error(&reply)?;
            let kinds: Vec<String> = serde_json::from_value(reply).expect("scripted path kinds");
            Ok(kinds
                .iter()
                .map(|kind| match kind.as_str() {
                    "Dir" => PathKind::Dir,
                    "File" => PathKind::File,
                    "Other" => PathKind::Other,
                    "Missing" => PathKind::Missing,
                    "Outside" => PathKind::Outside,
                    _ => panic!("invalid path kind {kind}"),
                })
                .collect())
        })
    }

    fn live_path_owners<'a>(
        &'a self,
        root: &'a str,
        exclude_session_id: &'a str,
        paths: Option<&'a BTreeSet<String>>,
    ) -> BoxFut<'a, Result<PathOwners, OwnershipReadError>> {
        Box::pin(async move {
            let reply = self.next(json!(["owners", root, exclude_session_id, paths]));
            ownership_error(&reply)?;
            Ok(serde_json::from_value(reply).expect("scripted owner rows"))
        })
    }

    fn operation_identity<'a>(
        &'a self,
        root: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, OwnershipReadError>> {
        Box::pin(async move {
            let reply = self.next(json!(["identity", root]));
            ownership_error(&reply)?;
            Ok(serde_json::from_value(reply).expect("scripted operation identity"))
        })
    }

    fn file_fingerprints<'a>(
        &'a self,
        root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, BTreeMap<String, Read<Option<String>>>> {
        Box::pin(async move {
            let reply = self.next(json!(["fingerprints", root, paths]));
            let replies: Map<String, Value> =
                serde_json::from_value(reply).expect("scripted fingerprints");
            replies
                .into_iter()
                .map(|(path, reply)| {
                    let digest = if let Some(value) = reply.get("available") {
                        Read::Available(value.as_str().map(str::to_owned))
                    } else if reply["unavailable"] == true {
                        Read::Unavailable
                    } else {
                        assert!(reply.is_null(), "invalid fingerprint reply {reply}");
                        Read::Missing
                    };
                    (path, digest)
                })
                .collect()
        })
    }

    fn resolve_edit_target<'a>(
        &'a self,
        raw: &'a str,
        cwd: Option<&'a str>,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<(String, String)>, OwnershipReadError>> {
        let reply = self.next(json!(["resolve", raw, cwd, project_id]));
        Box::pin(async move {
            ownership_error(&reply)?;
            Ok(serde_json::from_value(reply).expect("valid resolved edit target"))
        })
    }

    fn git_backed_targets<'a>(
        &'a self,
        root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Result<BTreeSet<String>, OwnershipReadError>> {
        let reply = self.next(json!(["backed", root, paths]));
        Box::pin(async move {
            ownership_error(&reply)?;
            Ok(serde_json::from_value(reply).expect("valid backed edit targets"))
        })
    }

    fn claimed_task_carriers<'a>(
        &'a self,
        session_id: &'a str,
        root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Result<ClaimedTaskCarriers, OwnershipReadError>> {
        let reply = self.next(json!(["carriers", session_id, root, paths]));
        Box::pin(async move {
            ownership_error(&reply)?;
            Ok(serde_json::from_value(reply).expect("valid task carriers"))
        })
    }

    fn has_calls_in_flight<'a>(
        &'a self,
        root: &'a str,
        current_execution_id: Option<&'a str>,
    ) -> BoxFut<'a, Read<bool>> {
        let reply = self.next(json!(["in_flight", root, current_execution_id]));
        Box::pin(async move {
            match reply {
                Value::Bool(in_flight) => Read::Available(in_flight),
                Value::Null => Read::Missing,
                Value::String(state) if state == "unavailable" => Read::Unavailable,
                _ => panic!("invalid in-flight state {reply}"),
            }
        })
    }

    fn unclaimed_found_work_candidates<'a>(
        &'a self,
        session_id: &'a str,
        armed_after: OffsetDateTime,
    ) -> BoxFut<'a, Read<Vec<UnclaimedFoundWorkRow>>> {
        Box::pin(async move {
            assert_eq!(
                armed_after.offset(),
                UtcOffset::UTC,
                "candidate query uses UTC"
            );
            let fraction = match armed_after.microsecond() {
                0 => String::new(),
                micros => format!(".{micros:06}"),
            };
            let cutoff = format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{fraction}+00:00",
                armed_after.year(),
                u8::from(armed_after.month()),
                armed_after.day(),
                armed_after.hour(),
                armed_after.minute(),
                armed_after.second(),
            );
            match self.next(json!(["candidates", session_id, cutoff])) {
                Value::String(state) if state == "missing" => Read::Missing,
                Value::String(state) if state == "unavailable" => Read::Unavailable,
                Value::Array(rows) => Read::Available(
                    rows.into_iter()
                        .map(|row| {
                            let Value::Object(mut row) = row else {
                                panic!("invalid candidate row {row}");
                            };
                            UnclaimedFoundWorkRow {
                                seq_num: row["seq_num"].as_i64(),
                                labels: row.remove("labels").expect("scripted row labels"),
                            }
                        })
                        .collect(),
                ),
                reply => panic!("invalid candidate read {reply}"),
            }
        })
    }

    fn found_work_assistant_row<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<FoundWorkAssistantRow>> {
        Box::pin(async move {
            scripted_found_work_read(self.next(json!(["assistant_row", session_id])), |row| {
                let row =
                    serde_json::from_value::<AssistantRow>(row).expect("scripted assistant row");
                FoundWorkAssistantRow {
                    last_assistant_content: row.last_assistant_content,
                    handoff_markdown: row.handoff_markdown,
                }
            })
        })
    }

    fn found_work_linked_tasks<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<Vec<FoundWorkLinkedTask>>> {
        Box::pin(async move {
            scripted_found_work_read(self.next(json!(["linked_tasks", session_id])), |rows| {
                serde_json::from_value::<Vec<LinkedTaskRow>>(rows)
                    .expect("scripted task links")
                    .into_iter()
                    .map(|row| FoundWorkLinkedTask {
                        created_in_session_id: row.created_in_session_id,
                        closed_in_session_id: row.closed_in_session_id,
                        closed_at: row
                            .closed_at
                            .map(|at| arm_time(&at).expect("scripted close time")),
                        labels: row.labels,
                        action: row.action,
                        link_created_at: row
                            .link_created_at
                            .map(|at| arm_time(&at).expect("scripted task link time")),
                        created_at: row
                            .created_at
                            .map(|at| arm_time(&at).expect("scripted task creation time")),
                        title: row.title,
                        description: row.description,
                        delegated_to_session_id: row.delegated_to_session_id,
                    })
                    .collect()
            })
        })
    }

    fn found_work_stop_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<StopSessionRow>> {
        Box::pin(async move {
            let reply = self.next(json!(["stop_session", session_id]));
            scripted_found_work_read(reply, |value| {
                let row: ScriptedStopSession = serde_json::from_value(value).unwrap();
                StopSessionRow {
                    project_id: row.project_id,
                    created_at: arm_time(&row.created_at).expect("valid session creation time"),
                }
            })
        })
    }

    fn found_work_validation_settings(&self) -> BoxFut<'_, Read<ValidationDetectionConfig>> {
        Box::pin(async move {
            let reply = self.next(json!(["stop_settings"]));
            scripted_found_work_read(reply, |value| serde_json::from_value(value).unwrap())
        })
    }

    fn found_work_project_metadata<'a>(
        &'a self,
        project_path: &'a str,
    ) -> BoxFut<'a, Read<Map<String, Value>>> {
        Box::pin(async move {
            let reply = self.next(json!(["stop_metadata", project_path]));
            scripted_found_work_read(reply, |value| serde_json::from_value(value).unwrap())
        })
    }

    fn found_work_transcript<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<(TranscriptScope, Box<dyn TranscriptEvidenceReads + Send>)>> {
        Box::pin(async move {
            let reply = self.next(json!(["stop_transcript", session_id]));
            scripted_found_work_read(reply, |value| {
                let source: ScriptedStopTranscript = serde_json::from_value(value).unwrap();
                let scope = TranscriptScope {
                    session: source.scope.session,
                    transcript: source.scope.transcript,
                    provider: source.scope.provider,
                };
                assert_eq!(
                    scope.session, session_id,
                    "{}: transcript session",
                    self.name
                );
                let transcript = StopTranscript {
                    scope: scope.clone(),
                    data: source.data,
                    open_refused: source.open_refused,
                };
                (
                    scope,
                    Box::new(transcript) as Box<dyn TranscriptEvidenceReads + Send>,
                )
            })
        })
    }

    fn confirm_found_work_shirk<'a>(
        &'a self,
        message: &'a str,
        user_prompt: &'a str,
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async move {
            scripted_found_work_read(
                self.next(json!(["confirm", message, user_prompt])),
                |reply| reply.as_bool().expect("scripted confirmation verdict"),
            )
        })
    }

    fn found_work_session_live<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<bool>> {
        Box::pin(async move {
            scripted_found_work_read(self.next(json!(["session_live", session_id])), |reply| {
                reply.as_bool().expect("scripted liveness")
            })
        })
    }

    fn found_work_scratchpad_scope<'a>(
        &'a self,
        project_path: Option<&'a str>,
        paths: &'a [&'a str],
    ) -> BoxFut<'a, Read<bool>> {
        Box::pin(async move {
            scripted_found_work_read(
                self.next(json!(["scratchpad_scope", project_path, paths])),
                |reply| reply.as_bool().expect("scripted scratchpad scope"),
            )
        })
    }
}

#[derive(Deserialize)]
struct AssistantRow {
    last_assistant_content: Option<String>,
    handoff_markdown: Option<String>,
}

#[derive(Deserialize)]
struct LinkedTaskRow {
    created_in_session_id: Option<String>,
    closed_in_session_id: Option<String>,
    closed_at: Option<Value>,
    labels: Vec<String>,
    #[serde(default)]
    action: String,
    link_created_at: Option<Value>,
    created_at: Option<Value>,
    #[serde(default)]
    title: String,
    description: Option<String>,
    delegated_to_session_id: Option<String>,
}

fn scripted_found_work_read<T>(reply: Value, decode: impl FnOnce(Value) -> T) -> Read<T> {
    match reply.as_str() {
        Some("missing") => Read::Missing,
        Some("unavailable") => Read::Unavailable,
        _ => Read::Available(decode(reply)),
    }
}

#[derive(Deserialize)]
struct ScriptedStopSession {
    project_id: Option<String>,
    created_at: Value,
}

#[derive(Deserialize)]
struct ScriptedStopTranscript {
    scope: ScriptedTranscriptScope,
    data: String,
    open_refused: bool,
}

#[derive(Deserialize)]
struct ScriptedTranscriptScope {
    session: String,
    transcript: String,
    provider: String,
}

struct StopTranscript {
    scope: TranscriptScope,
    data: String,
    open_refused: bool,
}

impl TranscriptEvidenceReads for StopTranscript {
    fn open_reverse(
        &mut self,
        _request: &ReverseRequest<'_>,
    ) -> Result<Box<dyn TranscriptHandle + '_>, EvidenceReadUnavailable> {
        panic!("unexpected reverse stop transcript open")
    }

    fn open_suffix(
        &mut self,
        request: &SuffixRequest<'_>,
    ) -> Result<Box<dyn TranscriptHandle + '_>, EvidenceReadUnavailable> {
        assert_eq!(request.scope, &self.scope, "admitted stop transcript scope");
        if self.open_refused {
            return Err(EvidenceReadUnavailable);
        }
        Ok(Box::new(Cursor::new(self.data.as_bytes())))
    }
}
