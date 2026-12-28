//! Integration facts captured from the same installed policy as the close decision.

use std::path::PathBuf;

use gobby_core::daemon_git::DaemonGit;
use serde_json::{Map, Value, json};

use super::{CloseRefusal, Git, all_ancestors, candidate_paths};

/// The branch setting from an effective installed policy, including its provenance failure.
#[derive(Clone, PartialEq)]
pub(in crate::close) enum BranchPolicy {
    Unavailable,
    Unset,
    Configured(Value),
}

impl BranchPolicy {
    pub(in crate::close) fn of(policy: Option<&Map<String, Value>>) -> Self {
        match policy {
            None => Self::Unavailable,
            Some(policy) => match policy.get("integration_branch") {
                Some(value) => Self::Configured(value.clone()),
                None => Self::Unset,
            },
        }
    }
}

pub(super) struct Integration {
    pub(super) repo: Option<PathBuf>,
    pub(super) main: Option<PathBuf>,
    pub(super) linked_count: usize,
    pub(super) resolved: Vec<String>,
    pub(super) candidate: Option<String>,
}

impl Integration {
    pub(super) async fn observe(
        &self,
        policy: Option<&BranchPolicy>,
        receipts: &Value,
        facts: &mut Map<String, Value>,
    ) -> Result<(), CloseRefusal> {
        let backend = DaemonGit::new();
        let main = self.main.as_deref().map(|root| Git {
            backend: &backend,
            root,
        });
        let repo = self.repo.as_deref().map(|root| Git {
            backend: &backend,
            root,
        });
        let complete = self.linked_count != 0 && self.resolved.len() == self.linked_count;
        let tip = match policy {
            Some(policy) => integration_tip(main.as_ref(), policy, facts).await?,
            None => None,
        };
        let target = main.as_ref().zip(tip.as_deref());
        let landed = match target {
            Some((git, tip)) if complete => all_ancestors(git, &self.resolved, tip).await,
            _ => false,
        };
        let mut scope = None;
        if complete && let Some(candidate) = self.candidate.as_deref() {
            let basis = target.or_else(|| repo.as_ref().map(|git| (git, candidate)));
            if let Some((git, tip)) = basis {
                scope = candidate_paths(git, tip, &self.resolved, candidate, receipts).await;
            }
        }
        facts.insert("integration_ancestry".into(), json!(landed));
        facts.insert("candidate_paths_available".into(), json!(scope.is_some()));
        facts.insert("candidate_paths".into(), json!(scope.unwrap_or_default()));
        Ok(())
    }
}

async fn integration_tip(
    main: Option<&Git<'_>>,
    policy: &BranchPolicy,
    facts: &mut Map<String, Value>,
) -> Result<Option<String>, CloseRefusal> {
    const INVALID: CloseRefusal = CloseRefusal::SnapshotUnavailable(
        "The configured integration branch is not a valid local branch name.",
    );
    const UNRESOLVED: CloseRefusal = CloseRefusal::SnapshotUnavailable(
        "The configured integration branch does not resolve to a local branch.",
    );
    let requested = match policy {
        BranchPolicy::Unavailable => {
            return Err(CloseRefusal::SnapshotUnavailable(
                "The installed project policy is unavailable for integration branch resolution.",
            ));
        }
        BranchPolicy::Unset => {
            let Some(main) = main else {
                return Ok(None);
            };
            let tip = match main.text(&["symbolic-ref", "--quiet", "HEAD"]).await {
                Some(branch) if branch.starts_with("refs/heads/") => main.commit(&branch).await,
                _ => None,
            };
            return Ok(tip);
        }
        BranchPolicy::Configured(requested) => requested,
    };
    let name = requested
        .as_str()
        .filter(|name| !name.is_empty() && !name.starts_with('-') && !name.starts_with("refs/"))
        .ok_or(INVALID)?;
    let branch = format!("refs/heads/{name}");
    let main = main.ok_or(UNRESOLVED)?;
    main.text(&["check-ref-format", &branch])
        .await
        .ok_or(INVALID)?;
    // Match the full ref and reject symbolic aliases of another ref. All later Git
    // queries use its captured commit, so a ref change cannot mix two different tips.
    let refs = main
        .text(&[
            "for-each-ref",
            "--format=%(refname)%00%(objectname)%00%(objecttype)%00%(symref)",
            "--",
            &branch,
        ])
        .await
        .ok_or(UNRESOLVED)?;
    let tip = refs
        .lines()
        .filter_map(|line| line.split_once('\0'))
        .find(|(name, _)| *name == branch)
        .and_then(|(_, object)| object.strip_suffix("\0commit\0"))
        .filter(|sha| crate::close::envelope_git::full_sha(sha))
        .ok_or(UNRESOLVED)?;
    // Capture the tip even if a move leaves ancestry and the path scope unchanged.
    facts.insert("integration_target_tip".into(), json!(tip));
    Ok(Some(tip.to_owned()))
}
