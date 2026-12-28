//! Classify a plan's completed sections from the project's coverage owners, proving a landed
//! commit only for a section's sole undelivered owner.

use std::{collections::HashMap, path::Path};

use gobby_core::git_checkout::CheckoutIdentity;
use gobby_core::postgres_pool::{Pool, TransactionError};
use uuid::Uuid;

use crate::{
    completion::{
        CoverageOwner, MissingCompletionIdentity, SectionCompletion, classify_section_completion,
        has_verified_landed_marked_task_commit,
    },
    coverage_owners::coverage_owners,
    document::PlanSectionDetails,
};

/// The admitted shared checkout and the plan checkout whose common Git directory it owns.
#[derive(Debug)]
pub struct LandingRoots {
    shared: CheckoutIdentity,
    validated: CheckoutIdentity,
}

impl LandingRoots {
    /// Bind the admitted primary to the identity observed during the sealed plan read.
    /// Missing or changed identities cannot confer a Git-derived completion exemption.
    pub fn verify(shared: &Path, validated: CheckoutIdentity) -> Option<Self> {
        if !validated.is_current() {
            return None;
        }
        let shared = if shared == validated.root_path() {
            validated.clone()
        } else {
            CheckoutIdentity::at_path(shared).ok()?
        };
        shared
            .owns_common_directory_of(&validated)
            .then_some(Self { shared, validated })
    }
}

#[derive(Debug)]
pub enum CompletedSectionsError {
    /// The project or plan identity is missing.
    Identity(MissingCompletionIdentity),
    /// The coverage-owner lookup failed (Python's `completed_section_exemptions_unavailable`).
    OwnersUnavailable(TransactionError),
}

impl CompletedSectionsError {
    /// Report an exemption failure without exposing database details.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Identity(_) => "no project or plan identity",
            Self::OwnersUnavailable(_) => "task lookup failed",
        }
    }
}

/// Read the owners of every covering label, classify the sections, then prove a landed commit
/// once per awaiting owner task. With no `roots`, or with an empty one, nothing is proven. A
/// failed lookup is an error; a failed Git read proves nothing. The returned `awaiting_proof` is
/// empty.
pub async fn completed_plan_sections<'a>(
    pool: &Pool,
    project_id: Uuid,
    plan_id: &str,
    details: &PlanSectionDetails<'a>,
    roots: Option<LandingRoots>,
) -> Result<SectionCompletion<'a>, CompletedSectionsError> {
    if plan_id.is_empty() {
        return Err(CompletedSectionsError::Identity(MissingCompletionIdentity));
    }
    let labels: Vec<String> = details
        .sections
        .iter()
        .flat_map(|section| {
            section.acceptance_items.iter().map(move |item| {
                format!("covers:{plan_id}:{}:{}", section.section_id, item.item_id)
            })
        })
        .collect();
    let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
    let records = coverage_owners(pool, project_id, &labels)
        .await
        .map_err(CompletedSectionsError::OwnersUnavailable)?;

    let task_ids: Vec<String> = records
        .iter()
        .map(|owner| owner.task_id.to_string())
        .collect();
    let owner_labels: Vec<Vec<&str>> = records
        .iter()
        .map(|owner| owner.labels.iter().map(String::as_str).collect())
        .collect();
    let project = project_id.to_string();
    let owners: Vec<CoverageOwner<'_>> = records
        .iter()
        .zip(&task_ids)
        .zip(&owner_labels)
        .map(|((owner, task_id), labels)| CoverageOwner {
            task_id,
            // The lookup is scoped to this project.
            project_id: &project,
            labels,
            is_epic: owner.is_epic,
            is_closed: owner.is_closed,
            closed_reason: owner.closed_reason.as_deref(),
            has_landed_commit: false,
        })
        .collect();
    let mut result = classify_section_completion(&project, plan_id, details, &owners)
        .map_err(CompletedSectionsError::Identity)?;

    let awaiting = std::mem::take(&mut result.awaiting_proof);
    let Some(roots) = roots else {
        return Ok(result);
    };
    let by_task: HashMap<&str, _> = task_ids.iter().map(String::as_str).zip(&records).collect();
    let mut proven: HashMap<String, bool> = HashMap::new();
    for (section_id, task_id) in awaiting {
        let landed = match proven.get(&task_id) {
            Some(&landed) => landed,
            None => {
                let landed = match by_task.get(task_id.as_str()) {
                    Some(owner) => {
                        let commits: Vec<&str> = owner.commits.iter().map(String::as_str).collect();
                        has_verified_landed_marked_task_commit(
                            &roots.shared,
                            &roots.validated,
                            &commits,
                            owner.seq_num,
                        )
                        .await
                    }
                    None => false,
                };
                proven.insert(task_id, landed);
                landed
            }
        };
        if landed {
            result.completed.insert(section_id);
        }
    }
    Ok(result)
}
