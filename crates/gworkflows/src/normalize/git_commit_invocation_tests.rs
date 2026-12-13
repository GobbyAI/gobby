use serde::Deserialize;

use super::{
    GitCommitInvocation, has_git_commit_invocation, parse_git_commit_invocations,
    resolve_commit_inspect_cwd,
};

#[derive(Deserialize)]
struct Case {
    name: String,
    command: String,
    invocations: Vec<GitCommitInvocation>,
}

#[test]
fn git_commit_invocations_match_python() {
    let fixture = include_str!("../../tests/fixtures/rule_1h_facts/git_commit_invocations.jsonl");
    let mut compared = 0;
    for line in fixture.lines() {
        let case: Case = serde_json::from_str(line).expect("valid Git commit invocation row");
        assert_eq!(
            parse_git_commit_invocations(&case.command),
            case.invocations,
            "{}",
            case.name,
        );
        assert_eq!(
            has_git_commit_invocation(&case.command),
            !case.invocations.is_empty(),
            "{}",
            case.name,
        );
        compared += 1;
    }
    assert_eq!(compared, 93);
}

#[derive(Deserialize)]
struct CwdCase {
    command: String,
    event_cwd: Option<String>,
    project_path: String,
    inspect_cwd: String,
}

#[test]
fn git_commit_inspect_cwd_matches_python() {
    let fixture = include_str!("../../tests/fixtures/rule_1h_facts/git_commit_inspect_cwd.jsonl");
    let mut compared = 0;
    for line in fixture.lines() {
        let case: CwdCase = serde_json::from_str(line).expect("valid Git commit directory row");
        let invocations = parse_git_commit_invocations(&case.command);
        let [invocation] = invocations.as_slice() else {
            panic!("expected one invocation for {}", case.command);
        };
        assert_eq!(
            resolve_commit_inspect_cwd(
                invocation.chdir.as_deref(),
                invocation.work_tree.as_deref(),
                case.event_cwd.as_deref(),
                &case.project_path,
            ),
            case.inspect_cwd,
            "{}",
            case.command,
        );
        compared += 1;
    }
    assert_eq!(compared, 10);
}
