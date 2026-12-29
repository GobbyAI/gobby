//! Git observations used by the explicit close envelope.

use std::path::{Path, PathBuf};
use std::time::Duration;

use gobby_core::daemon_git::{DaemonGit, GitOutcome, GitRequest};

use super::CloseRefusal;

const TIMEOUT: Duration = Duration::from_secs(30);

/// Append the candidate link or move it to the tip when it descends from every other link.
pub(super) async fn extend_linked(
    repo: &Git<'_>,
    linked: &mut Vec<String>,
    full: &str,
) -> Result<(), CloseRefusal> {
    let same = |sha: &String| full.starts_with(sha.as_str()) || sha.starts_with(full);
    if !linked.iter().any(same) {
        let short = repo
            .text(&["rev-parse", "--short", full])
            .await
            .ok_or(CloseRefusal::InvalidCommit)?;
        linked.push(short);
        return Ok(());
    }
    if linked.last().is_some_and(|last| !same(last)) {
        for other in linked.iter().filter(|sha| !same(sha)) {
            let Some(other) = repo.commit(other).await else {
                return Ok(());
            };
            if !repo.ancestor(&other, full).await {
                return Ok(());
            }
        }
        linked.sort_by_key(same);
    }
    Ok(())
}

/// Which of `paths` Git reports changed, added, deleted or untracked under the checkout `root`,
/// or `None` when Git cannot answer in full. A rename counts as both of its paths.
pub async fn dirty_paths(
    backend: &DaemonGit,
    root: &Path,
    paths: &std::collections::BTreeSet<String>,
) -> Option<std::collections::BTreeSet<String>> {
    Git { backend, root }.dirty_paths(paths).await
}

pub(super) struct Git<'a> {
    pub(super) backend: &'a DaemonGit,
    pub(super) root: &'a Path,
}

impl Git<'_> {
    pub(super) async fn dirty_paths(
        &self,
        paths: &std::collections::BTreeSet<String>,
    ) -> Option<std::collections::BTreeSet<String>> {
        let mut dirty = std::collections::BTreeSet::new();
        if paths.is_empty() {
            return Some(dirty);
        }
        let mut args = vec![
            "-c",
            "core.fsmonitor=false",
            "--literal-pathspecs",
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
            "--",
        ];
        args.extend(paths.iter().map(String::as_str));
        let status = self.run(&args).await?;
        if !status.is_empty() && !status.ends_with('\0') {
            return None;
        }
        for record in status.split_terminator('\0') {
            if record.as_bytes().get(2) != Some(&b' ') {
                return None;
            }
            let path = record.get(3..).filter(|path| !path.is_empty())?;
            dirty.insert(path.to_owned());
        }
        Some(dirty)
    }

    pub(super) async fn run(&self, args: &[&str]) -> Option<String> {
        match self.outcome(args).await {
            GitOutcome::Exited {
                code: 0, stdout, ..
            } => String::from_utf8(stdout).ok(),
            _ => None,
        }
    }

    pub(super) async fn text(&self, args: &[&str]) -> Option<String> {
        self.run(args)
            .await
            .map(|text| text.trim_end_matches('\n').to_owned())
    }

    async fn outcome(&self, args: &[&str]) -> GitOutcome {
        self.backend
            .run(GitRequest::new(
                self.root,
                ["--no-replace-objects"]
                    .into_iter()
                    .chain(args.iter().copied()),
                TIMEOUT,
            ))
            .await
    }

    pub(super) async fn commit(&self, revision: &str) -> Option<String> {
        self.text(&[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{revision}^{{commit}}"),
        ])
        .await
        .filter(|sha| full_sha(sha))
    }

    pub(super) async fn ancestor(&self, earlier: &str, later: &str) -> bool {
        matches!(
            self.outcome(&["merge-base", "--is-ancestor", earlier, later])
                .await,
            GitOutcome::Exited { code: 0, .. }
        )
    }

    pub(super) async fn main_root(&self) -> Option<PathBuf> {
        let common = self
            .text(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .await?;
        Some(Path::new(&common).parent()?.to_owned())
    }
}

pub(super) fn full_sha(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
