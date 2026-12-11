//! Provider model-context coverage. The same auditor can be invoked after
//! capability publication or metadata replacement.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use gobby_core::route_family::BoxFut;
use serde::Serialize;

pub type ModelIdentity = (String, String);

#[derive(Clone, Debug)]
pub struct Candidate {
    pub provider: String,
    pub model: String,
    pub context_length: Option<i32>,
}

#[derive(Default)]
pub struct CoverageInput {
    pub models: Vec<Candidate>,
    pub registry_context: BTreeMap<String, i32>,
    pub aliases: BTreeMap<ModelIdentity, String>,
    pub excluded: BTreeSet<ModelIdentity>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Notice {
    Unresolved {
        count: usize,
        sample: Vec<String>,
        omitted: usize,
    },
    MissingTargets {
        count: usize,
        sample: Vec<String>,
        omitted: usize,
    },
    CoverageRecovered,
    AliasTargetsRecovered,
}

type Findings = BTreeMap<String, BTreeSet<String>>;

#[derive(Default)]
struct Prior {
    unresolved: Findings,
    missing_targets: Findings,
}

#[derive(Default)]
pub struct CoverageAuditor {
    prior: Mutex<Prior>,
}

fn normalized(value: &str) -> String {
    value.trim().to_lowercase()
}

fn bounded(values: &BTreeSet<String>) -> (Vec<String>, usize) {
    (
        values.iter().take(10).cloned().collect(),
        values.len().saturating_sub(10),
    )
}

impl CoverageAuditor {
    /// Observe an input snapshot, reporting only changed sets (including recovery).
    pub fn audit(&self, input: &CoverageInput) -> Vec<Notice> {
        let mut unresolved = Findings::new();
        let mut missing_targets = Findings::new();
        let aliases: BTreeMap<_, _> = input
            .aliases
            .iter()
            .map(|((provider, model), target)| {
                (
                    (normalized(provider), normalized(model)),
                    normalized(target),
                )
            })
            .collect();
        let excluded: BTreeSet<_> = input
            .excluded
            .iter()
            .map(|(provider, model)| (normalized(provider), normalized(model)))
            .collect();
        let metadata: BTreeMap<_, _> = input
            .registry_context
            .iter()
            .map(|(model, limit)| (normalized(model), *limit))
            .collect();
        let resolved = |model: &str| {
            metadata
                .get(&normalized(model))
                .is_some_and(|limit| *limit > 0)
        };
        for candidate in &input.models {
            if candidate.provider.starts_with("__local_context__:") {
                continue;
            }
            let key = (
                normalized(&candidate.provider),
                normalized(&candidate.model),
            );
            if excluded.contains(&key)
                || candidate.context_length.is_some_and(|length| length > 0)
                || resolved(&candidate.model)
            {
                continue;
            }
            if let Some(target) = aliases.get(&key) {
                if resolved(target) {
                    continue;
                }
                missing_targets
                    .entry(candidate.provider.clone())
                    .or_default()
                    .insert(format!("{} -> {target}", candidate.model));
            }
            unresolved
                .entry(candidate.provider.clone())
                .or_default()
                .insert(candidate.model.clone());
        }
        let mut prior = self
            .prior
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut notices = Vec::new();
        let providers: BTreeSet<_> = unresolved.keys().chain(prior.unresolved.keys()).collect();
        for provider in providers {
            let empty = BTreeSet::new();
            let current = unresolved.get(provider).unwrap_or(&empty);
            if prior.unresolved.get(provider).unwrap_or(&empty) == current {
                continue;
            }
            if current.is_empty() {
                tracing::info!("Provider {provider} context metadata coverage recovered");
                notices.push(Notice::CoverageRecovered);
            } else {
                let (sample, omitted) = bounded(current);
                tracing::info!(
                    "Provider {provider} has {} models without context metadata: {}{}",
                    current.len(),
                    sample.join(", "),
                    suffix(omitted)
                );
                notices.push(Notice::Unresolved {
                    count: current.len(),
                    sample,
                    omitted,
                });
            }
        }
        let providers: BTreeSet<_> = missing_targets
            .keys()
            .chain(prior.missing_targets.keys())
            .collect();
        for provider in providers {
            let empty = BTreeSet::new();
            let current = missing_targets.get(provider).unwrap_or(&empty);
            if prior.missing_targets.get(provider).unwrap_or(&empty) == current {
                continue;
            }
            if current.is_empty() {
                tracing::info!("Provider {provider} model metadata alias targets recovered");
                notices.push(Notice::AliasTargetsRecovered);
            } else {
                let (sample, omitted) = bounded(current);
                tracing::warn!(
                    "Provider {provider} has {} configured alias targets missing from model_metadata: {}{}",
                    current.len(),
                    sample.join(", "),
                    suffix(omitted)
                );
                notices.push(Notice::MissingTargets {
                    count: current.len(),
                    sample,
                    omitted,
                });
            }
        }
        prior.unresolved = unresolved;
        prior.missing_targets = missing_targets;
        notices
    }
}

fn suffix(omitted: usize) -> String {
    if omitted == 0 {
        String::new()
    } else {
        format!("; {omitted} omitted")
    }
}

#[derive(Debug)]
pub struct AuditFailure;

pub trait CoverageAudit: Send + Sync {
    fn audit(&self) -> BoxFut<'_, Result<(), AuditFailure>>;
}
