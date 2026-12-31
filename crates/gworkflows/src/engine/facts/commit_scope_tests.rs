use serde::Deserialize;
use serde_json::Value;

use super::{CommitScope, parse_commit_scope, parse_fast_forward};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Case {
    CommitScope {
        name: String,
        command: Value,
        answer: Option<CommitScope>,
    },
    FastForward {
        name: String,
        command: Value,
        answer: Option<(String, Option<String>)>,
    },
}

fn cases() -> impl Iterator<Item = Case> {
    include_str!("../../../tests/fixtures/rule_1h_facts/commit_scope_and_fast_forward.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid commit scope or fast-forward row"))
}

#[test]
fn parse_commit_scope_matches_python() {
    let mut compared = 0;
    for case in cases() {
        if let Case::CommitScope {
            name,
            command,
            answer,
        } = case
        {
            assert_eq!(parse_commit_scope(&command), answer, "{name}");
            compared += 1;
        }
    }
    assert_eq!(compared, 99);
}

#[test]
fn parse_fast_forward_matches_python() {
    let mut compared = 0;
    for case in cases() {
        if let Case::FastForward {
            name,
            command,
            answer,
        } = case
        {
            assert_eq!(parse_fast_forward(&command), answer, "{name}");
            compared += 1;
        }
    }
    assert_eq!(compared, 23);
}

/// `rtk [options] git …` runs Git. Python does not read it; operator decision, #27661.
#[test]
fn git_through_rtk_has_the_scope_of_plain_git() {
    for spelling in ["rtk git", "/opt/tools/rtk git", "rtk -vv --skip-env git"] {
        for commit in [
            "commit -m sample -- notes.txt",
            "-C checkout commit -m sample",
        ] {
            let plain = parse_commit_scope(&format!("git {commit}").into());
            assert!(plain.is_some(), "git {commit}");
            let command = format!("{spelling} {commit}");
            assert_eq!(
                parse_commit_scope(&command.clone().into()),
                plain,
                "{command}"
            );
        }
        let chained = |git: &str| {
            parse_commit_scope(
                &format!("{git} add notes.txt && {git} commit -m sample -- notes.txt").into(),
            )
        };
        assert!(chained("git").is_some(), "plain add and commit");
        assert_eq!(
            chained(spelling),
            chained("git"),
            "{spelling} add and commit"
        );

        let command = format!("{spelling} -C checkout merge --ff-only topic");
        assert_eq!(
            parse_fast_forward(&command.clone().into()),
            Some(("topic".to_owned(), Some("checkout".to_owned()))),
            "{command}"
        );
    }
    let other = "rtk grep git commit".to_owned();
    assert_eq!(parse_commit_scope(&other.into()), None);
}
