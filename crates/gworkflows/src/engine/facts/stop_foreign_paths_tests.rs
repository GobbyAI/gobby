use std::collections::VecDeque;
use std::sync::Mutex;

use serde::Deserialize;
use serde_json::{Value, json};

use super::super::foreign_dirty_edit::ownership_oracle_tests::{FakeReads, Step};
use super::super::ownership_evidence::Paths;
use super::super::reads::CleanLedgerRelease;
use super::foreign_owned_dirty_paths;

#[derive(Deserialize)]
struct Case {
    name: String,
    session_id: String,
    project_path: String,
    owner_read: OwnerRead,
    git_read: Option<GitRead>,
    answer: Answer,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OwnerRead {
    Available { answer: Value },
    Failed { error: String },
}

#[derive(Deserialize)]
struct GitRead {
    paths: Vec<String>,
    status: i32,
    stdout: String,
}

#[derive(Deserialize)]
struct Answer {
    foreign_paths: Paths,
    releases: Vec<CleanLedgerRelease>,
}

fn step(call: Value, reply: Value) -> Step {
    serde_json::from_value(json!({"call": call, "reply": reply})).expect("valid scripted read")
}

#[tokio::test]
async fn stop_foreign_paths_and_clean_releases_match_python() {
    let fixture = include_str!("../../../tests/fixtures/rule_1h_facts/stop_foreign_paths.jsonl");
    let mut compared = 0;
    for row in fixture.lines() {
        let case: Case = serde_json::from_str(row).expect("valid foreign stop paths row");
        let owner_reply = match case.owner_read {
            OwnerRead::Available { answer } => answer,
            OwnerRead::Failed { error } if error == "database" => {
                json!({"error": "database ownership inspection failed"})
            }
            OwnerRead::Failed { error } => panic!("{}: unknown owner error {error}", case.name),
        };
        let mut steps = VecDeque::from([step(
            json!(["owners", case.project_path, case.session_id, null]),
            owner_reply,
        )]);
        if let Some(git) = case.git_read {
            let mut args: Vec<_> = [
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
            .into_iter()
            .map(str::to_owned)
            .collect();
            args.extend(git.paths);
            steps.push_back(step(
                json!(["git", case.project_path, args, 10]),
                json!({"code": git.status, "stdout": git.stdout}),
            ));
        }
        let reads = FakeReads {
            name: &case.name,
            steps: Mutex::new(steps),
        };
        let (paths, mut releases) =
            foreign_owned_dirty_paths(&reads, &case.session_id, &case.project_path).await;
        assert_eq!(
            paths, case.answer.foreign_paths,
            "{}: foreign paths",
            case.name
        );
        releases.sort_by(|a, b| a.owner_session_id.cmp(&b.owner_session_id));
        assert_eq!(
            releases, case.answer.releases,
            "{}: clean releases",
            case.name
        );
        let unread = reads.steps.into_inner().unwrap();
        assert!(
            unread.is_empty(),
            "{}: first unread call was {}",
            case.name,
            unread.front().unwrap().call
        );
        compared += 1;
    }
    assert_eq!(compared, 13);
}
