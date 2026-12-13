use serde_json::Value;

#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Deserialize))]
pub(super) struct CommitScope {
    pub(super) pathspecs: Vec<String>,
    pub(super) chdir: Option<String>,
    pub(super) all_tracked: bool,
    pub(super) include_staged: bool,
    pub(super) added_paths: Vec<String>,
}

pub(super) fn parse_commit_scope(_command: &Value) -> Option<CommitScope> {
    None
}

pub(super) fn parse_fast_forward(_command: &Value) -> Option<(String, Option<String>)> {
    None
}

#[cfg(test)]
#[path = "commit_scope_tests.rs"]
mod tests;
