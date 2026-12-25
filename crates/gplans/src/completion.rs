use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
#[cfg(unix)]
use std::{borrow::Cow, path::Path};

#[cfg(unix)]
use gobby_core::git_checkout::{Checkout, CheckoutIdentity, Unavailable};

use crate::document::PlanSectionDetails;

/// Task facts supplied by the project-scoped coverage lookup.
pub struct CoverageOwner<'a> {
    pub task_id: &'a str,
    pub project_id: &'a str,
    pub labels: &'a [&'a str],
    pub is_epic: bool,
    pub is_closed: bool,
    pub closed_reason: Option<&'a str>,
    /// The caller verified that a task commit is reachable from both checkouts.
    pub has_landed_commit: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SectionCompletion<'a> {
    pub completed: BTreeSet<&'a str>,
    pub executed: BTreeSet<&'a str>,
    /// Sections not yet completed whose sole, undelivered owner would complete them with a
    /// landed commit, mapped to that owner's task ID.
    pub awaiting_proof: BTreeMap<&'a str, String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct MissingCompletionIdentity;

/// Classify accepted deliverables from a complete set of supplied coverage owners.
pub fn classify_section_completion<'a>(
    project_id: &str,
    plan_id: &str,
    details: &PlanSectionDetails<'a>,
    owners: &[CoverageOwner<'_>],
) -> Result<SectionCompletion<'a>, MissingCompletionIdentity> {
    if project_id.is_empty() || plan_id.is_empty() {
        return Err(MissingCompletionIdentity);
    }

    let mut owners_by_label: HashMap<_, Vec<_>> = HashMap::new();
    let mut seen = HashSet::new();
    for owner in owners {
        seen.clear();
        for &label in owner.labels {
            if seen.insert(label) {
                owners_by_label.entry(label).or_default().push(owner);
            }
        }
    }

    let mut result = SectionCompletion::default();
    for section in &details.sections {
        let section_id = section.section_id;
        if section.acceptance_items.is_empty() {
            continue;
        }

        let Some(coverage) = section
            .acceptance_items
            .iter()
            .map(|item| {
                let label = format!("covers:{plan_id}:{section_id}:{}", item.item_id);
                let tasks = owners_by_label.get(label.as_str())?;
                Some((label, tasks))
            })
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };

        if coverage.iter().all(|(_, tasks)| {
            tasks
                .iter()
                .all(|task| task.project_id == project_id && !task.is_epic && task.is_closed)
                && tasks.iter().any(|task| task.closed_reason == Some("done"))
        }) {
            result.executed.insert(section_id);
        }

        if let Some([owner]) = coverage.first().map(|(_, tasks)| tasks.as_slice())
            && owner.project_id == project_id
            && !matches!(owner.closed_reason, Some("superseded" | "wont_do" | "moot"))
            && coverage.iter().all(
                |(_, tasks)| matches!(tasks.as_slice(), [task] if task.task_id == owner.task_id),
            )
        {
            let owner_labels: HashSet<_> = owner.labels.iter().copied().collect();
            if coverage
                .iter()
                .all(|(label, _)| owner_labels.contains(label.as_str()))
            {
                if (owner.is_closed && owner.closed_reason == Some("done"))
                    || owner.has_landed_commit
                {
                    result.completed.insert(section_id);
                } else {
                    result
                        .awaiting_proof
                        .insert(section_id, owner.task_id.to_owned());
                }
            }
        }
    }
    Ok(result)
}

/// Check whether one supplied full task commit ID is an ancestor of both checkout HEADs.
#[cfg(unix)]
pub async fn has_landed_task_commit(
    shared_checkout: &Path,
    validated_checkout: &Path,
    commit_ids: &[&str],
) -> bool {
    prove_landed_task_commit(
        shared_checkout,
        validated_checkout,
        commit_ids,
        CommitIds::Exact,
    )
    .await
}

/// Prove landing using commit IDs recorded on a task, including legacy short IDs.
#[cfg(unix)]
pub async fn has_landed_recorded_task_commit(
    shared_checkout: &Path,
    validated_checkout: &Path,
    commit_ids: &[&str],
) -> bool {
    prove_landed_task_commit(
        shared_checkout,
        validated_checkout,
        commit_ids,
        CommitIds::Recorded,
    )
    .await
}

/// Prove landing using a task's recorded commit IDs and its marked commits in shared history.
#[cfg(unix)]
pub async fn has_landed_marked_task_commit(
    shared_checkout: &Path,
    validated_checkout: &Path,
    commit_ids: &[&str],
    task_seq: Option<i64>,
) -> bool {
    prove_landed_task_commit(
        shared_checkout,
        validated_checkout,
        commit_ids,
        CommitIds::Marked(task_seq),
    )
    .await
}

#[cfg(unix)]
pub(crate) async fn has_verified_landed_marked_task_commit(
    shared: &CheckoutIdentity,
    validated: &CheckoutIdentity,
    commit_ids: &[&str],
    task_seq: Option<i64>,
) -> bool {
    if commit_ids.is_empty() && task_seq.is_none() {
        return false;
    }
    let Ok(shared_checkout) = Checkout::open_verified(shared).await else {
        return false;
    };
    let validated_checkout = if shared == validated {
        None
    } else {
        match Checkout::open_verified(validated).await {
            Ok(checkout) => Some(checkout),
            Err(_) => return false,
        }
    };
    prove_commits(
        &shared_checkout,
        validated_checkout.as_ref().unwrap_or(&shared_checkout),
        commit_ids,
        CommitIds::Marked(task_seq),
    )
    .await
        && shared.is_current()
        && validated.is_current()
}

#[cfg(unix)]
enum CommitIds {
    Exact,
    Recorded,
    /// Recorded IDs, then the commits the shared history marks with this task sequence.
    Marked(Option<i64>),
}

#[cfg(unix)]
async fn prove_landed_task_commit(
    shared_checkout: &Path,
    validated_checkout: &Path,
    commit_ids: &[&str],
    kind: CommitIds,
) -> bool {
    if commit_ids.is_empty() && !matches!(kind, CommitIds::Marked(Some(_))) {
        return false;
    }
    let Ok(shared) = Checkout::open(shared_checkout).await else {
        return false;
    };
    let Ok(validated) = Checkout::open(validated_checkout).await else {
        return false;
    };
    prove_commits(&shared, &validated, commit_ids, kind).await
}

#[cfg(unix)]
async fn prove_commits(
    shared: &Checkout,
    validated: &Checkout,
    commit_ids: &[&str],
    kind: CommitIds,
) -> bool {
    // As in Python, the history is read before any candidate, and a failed read proves nothing.
    let marked = match kind {
        CommitIds::Marked(Some(seq)) => match shared.task_marked_commits(seq).await {
            Ok(marked) => marked,
            Err(_) => return false,
        },
        _ => Vec::new(),
    };

    let recorded = commit_ids.iter().map(|&oid| (oid, true));
    let found = marked.iter().map(|oid| (oid.as_str(), false));
    for (oid, is_recorded) in recorded.chain(found) {
        let full = if is_recorded && !matches!(kind, CommitIds::Exact) {
            match expand_in_both(shared, validated, oid).await {
                Ok(Some(full)) => full,
                Ok(None) => continue,
                Err(_) => return false,
            }
        } else {
            Cow::Borrowed(oid)
        };
        match shared.is_exact_commit_ancestor_of_head(&full).await {
            Ok(true) => {}
            Ok(false) => continue,
            Err(_) => return false,
        }
        match validated.is_exact_commit_ancestor_of_head(&full).await {
            Ok(true) => return true,
            Ok(false) => {}
            Err(_) => return false,
        }
    }
    false
}

#[cfg(unix)]
async fn expand_in_both<'a>(
    shared: &Checkout,
    validated: &Checkout,
    oid: &'a str,
) -> Result<Option<Cow<'a, str>>, Unavailable> {
    let Some(full) = shared.expand_object_id(oid).await? else {
        return Ok(None);
    };
    if validated.expand_object_id(oid).await?.as_deref() == Some(full.as_ref()) {
        Ok(Some(full))
    } else {
        Ok(None)
    }
}
