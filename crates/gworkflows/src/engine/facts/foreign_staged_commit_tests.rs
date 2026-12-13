use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use gobby_core::git_child::{GitChildError, GitExit, GitOutput};
use gobby_core::route_family::BoxFut;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{FactReads, StagedCommitConflict, StagedCommitInput, foreign_staged_commit_conflict};
use crate::engine::facts::reads::{OwnershipReadError, PathOwners};
use crate::engine::observers::Read;
use crate::seams::PathKind;

#[derive(Deserialize)]
struct Case {
    name: String,
    input: Input,
    steps: VecDeque<Step>,
    answer: StagedCommitConflict,
}

#[derive(Deserialize)]
struct Input {
    shell_tool: bool,
    undecodable_input: bool,
    command: String,
    cwd: Option<String>,
    project_path: String,
    session_id: String,
    variables: Option<Map<String, Value>>,
}

impl Input {
    fn borrowed(&self) -> StagedCommitInput<'_> {
        StagedCommitInput {
            shell_tool: self.shell_tool,
            undecodable_input: self.undecodable_input,
            command: &self.command,
            cwd: self.cwd.as_deref(),
            project_path: &self.project_path,
            session_id: &self.session_id,
            variables: self.variables.as_ref(),
        }
    }
}

#[derive(Deserialize)]
struct Step {
    call: Value,
    reply: Value,
}

struct FakeReads<'a> {
    name: &'a str,
    steps: Mutex<VecDeque<Step>>,
}

impl FakeReads<'_> {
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
            assert_eq!(timeout.subsec_nanos(), 0, "whole-second Git deadline");
            git_reply(&self.next(json!(["git", cwd, args, timeout.as_secs()])))
        })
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
}

#[tokio::test]
async fn foreign_staged_commit_matches_python() {
    let fixture = include_str!("../../../tests/fixtures/rule_1h_facts/foreign_staged_commit.jsonl");
    let mut compared = 0;
    for line in fixture.lines() {
        let case: Case = serde_json::from_str(line).expect("valid staged-commit ownership row");
        let reads = FakeReads {
            name: &case.name,
            steps: Mutex::new(case.steps),
        };
        let result = foreign_staged_commit_conflict(&reads, case.input.borrowed()).await;
        assert_eq!(result, case.answer, "{}", case.name);
        let unread = reads.steps.into_inner().unwrap();
        assert!(
            unread.is_empty(),
            "{}: first unread call was {}",
            case.name,
            unread.front().unwrap().call
        );
        compared += 1;
    }
    assert_eq!(compared, 54);
}
