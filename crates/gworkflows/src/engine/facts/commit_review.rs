use serde_json::{Map, Value};

use super::FactReads;

pub(super) struct CommitReviewInput<'a> {
    pub(super) command: &'a Value,
    pub(super) cwd: Option<&'a str>,
    pub(super) project_path: &'a str,
    pub(super) project_id: Option<&'a str>,
    pub(super) session_id: Option<&'a str>,
    pub(super) variables: Option<&'a Map<String, Value>>,
    pub(super) integration_branch: Option<&'a str>,
    pub(super) base_merge: bool,
}

#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Deserialize))]
pub(super) struct CommitReviewScope {
    pub(super) has_reviewable_paths: bool,
    pub(super) session_owned_reviewable_paths: Option<Vec<String>>,
    pub(super) records_only_plan_paths: bool,
}

pub(super) async fn inspect_commit_review_scope(
    _reads: &dyn FactReads,
    _input: CommitReviewInput<'_>,
) -> CommitReviewScope {
    CommitReviewScope {
        has_reviewable_paths: true,
        session_owned_reviewable_paths: None,
        records_only_plan_paths: false,
    }
}

#[cfg(test)]
#[path = "commit_review_tests.rs"]
mod tests;
