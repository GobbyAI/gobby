use std::collections::{BTreeSet, HashMap, HashSet};
#[cfg(unix)]
use std::path::Path;

#[cfg(unix)]
use gobby_core::git_checkout::Checkout;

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
            && ((owner.is_closed && owner.closed_reason == Some("done")) || owner.has_landed_commit)
            && coverage.iter().all(
                |(_, tasks)| matches!(tasks.as_slice(), [task] if task.task_id == owner.task_id),
            )
        {
            let owner_labels: HashSet<_> = owner.labels.iter().copied().collect();
            if coverage
                .iter()
                .all(|(label, _)| owner_labels.contains(label.as_str()))
            {
                result.completed.insert(section_id);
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
    if commit_ids.is_empty() {
        return false;
    }
    let Ok(shared) = Checkout::open(shared_checkout).await else {
        return false;
    };
    let Ok(validated) = Checkout::open(validated_checkout).await else {
        return false;
    };

    for &oid in commit_ids {
        match shared.is_exact_commit_ancestor_of_head(oid).await {
            Ok(true) => {}
            Ok(false) => continue,
            Err(_) => return false,
        }
        match validated.is_exact_commit_ancestor_of_head(oid).await {
            Ok(true) => return true,
            Ok(false) => {}
            Err(_) => return false,
        }
    }
    false
}

/// Prove landing using commit IDs recorded on a task, including legacy short IDs.
#[cfg(unix)]
pub async fn has_landed_recorded_task_commit(
    shared_checkout: &Path,
    validated_checkout: &Path,
    commit_ids: &[&str],
) -> bool {
    has_landed_task_commit(shared_checkout, validated_checkout, commit_ids).await
}
