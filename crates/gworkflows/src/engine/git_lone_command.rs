//! The closed git command grammar for authored merge credit (`git_lone_command.py`).

use std::sync::LazyLock;

use regex::Regex;

#[derive(PartialEq, Eq)]
pub(super) enum GitOperation {
    Merge,
    MergeContinue,
    Commit,
}

pub(super) struct GitCall<'a> {
    pub operation: GitOperation,
    pub target: Option<&'a str>,
}

pub(super) fn lone_git_command(command: &str) -> Option<GitCall<'_>> {
    static FORMS: LazyLock<Regex> = LazyLock::new(|| {
        let path = r"[A-Za-z0-9._/][A-Za-z0-9._/-]*";
        Regex::new(&format!(
            concat!(
                r"\Agit(?: -C (?P<target>{0}))? (?:",
                r"(?P<merge>merge(?: --no-ff)?(?: --no-edit)? {0})|",
                r"(?P<continue>merge --continue)|",
                r"commit(?: --no-edit|(?: --no-edit)? -m '[A-Za-z0-9 ._:#()/,\-]+'))\z",
            ),
            path
        ))
        .expect("lone git command grammar")
    });
    let matched = FORMS.captures(command)?;
    let operation = if matched.name("merge").is_some() {
        GitOperation::Merge
    } else if matched.name("continue").is_some() {
        GitOperation::MergeContinue
    } else {
        GitOperation::Commit
    };
    Some(GitCall {
        operation,
        target: matched.name("target").map(|target| target.as_str()),
    })
}
