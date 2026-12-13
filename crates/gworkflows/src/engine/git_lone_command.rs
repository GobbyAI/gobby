//! The closed git command grammar for authored merge credit and base-merge steps
//! (`git_lone_command.py`).

use std::sync::LazyLock;

use regex::Regex;

pub(super) enum GitOperation<'a> {
    /// The ref it merges.
    Merge(&'a str),
    MergeContinue,
    MergeAbort,
    Commit,
    /// The paths after `--`, one space apart.
    Add(&'a str),
}

pub(super) struct GitCall<'a> {
    pub operation: GitOperation<'a>,
    pub target: Option<&'a str>,
}

pub(super) fn lone_git_command(command: &str) -> Option<GitCall<'_>> {
    static FORMS: LazyLock<Regex> = LazyLock::new(|| {
        let path = r"[A-Za-z0-9._/][A-Za-z0-9._/-]*";
        Regex::new(&format!(
            concat!(
                r"\Agit(?: -C (?P<target>{0}))? (?:",
                r"merge(?: --no-ff)?(?: --no-edit)? (?P<merge>{0})|",
                r"(?P<continue>merge --continue)|",
                r"(?P<abort>merge --abort)|",
                r"add -- (?P<add>{0}(?: {0})*)|",
                r"commit(?: --no-edit|(?: --no-edit)? -m '[A-Za-z0-9 ._:#()/,\-]+'))\z",
            ),
            path
        ))
        .expect("lone git command grammar")
    });
    let matched = FORMS.captures(command)?;
    let text = |name| matched.name(name).map(|text| text.as_str());
    let operation = if let Some(reference) = text("merge") {
        GitOperation::Merge(reference)
    } else if text("continue").is_some() {
        GitOperation::MergeContinue
    } else if text("abort").is_some() {
        GitOperation::MergeAbort
    } else if let Some(paths) = text("add") {
        GitOperation::Add(paths)
    } else {
        GitOperation::Commit
    };
    Some(GitCall {
        operation,
        target: text("target"),
    })
}
