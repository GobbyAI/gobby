//! Atomic registration of native periodic cohorts.

use std::sync::Arc;

use crate::periodic::natives::{CohortPolicy, NativeEntry};
use crate::periodic::registry::CohortRefusal;
use crate::periodic::{GroupSpec, NativeStep, Registry, SegmentSpec};

/// The captured cadence and ready receipt a bound entry's group takes.
pub(super) fn publish_settings(registry: &Registry, entry: &NativeEntry) {
    if let Some(resolve) = entry.cadence {
        registry.set_captured_cadence(entry.group, resolve);
    }
    if let Some(ready) = entry.ready {
        registry.set_step_ready(entry.group, entry.step, ready);
    }
}

/// One staged cohort: the member keys its registration wants, and the entries that named it.
pub(super) struct Cohort<'a> {
    pub(super) policy: CohortPolicy,
    /// The row the cohort stages, and the key of its fixed refusal.
    pub(super) group: &'static str,
    /// The (group, step) keys the cohort binds: its explicit list, or every step of its row.
    wanted: Vec<(&'a str, &'a str)>,
    /// Each entry that named the cohort, with its step when it was eligible and constructed.
    pub(super) staged: Vec<(&'a NativeEntry, Option<Arc<dyn NativeStep>>)>,
    /// Set when the registration itself is wrong, including a member whose ready receipt or
    /// cadence another registration in its row also declares.
    pub(super) invalid: bool,
}

impl Cohort<'_> {
    pub(super) fn claims(&self, group: &str, step: &str) -> bool {
        self.wanted.contains(&(group, step))
    }

    /// Whether the registration is wrong: planned invalid, or a member key outside or repeated
    /// in the wanted set.
    fn is_invalid(&self) -> bool {
        let keys: Vec<(&str, &str)> = self
            .staged
            .iter()
            .map(|(entry, _)| (entry.group, entry.step))
            .collect();
        let repeated = keys
            .iter()
            .enumerate()
            .any(|(index, key)| keys[..index].contains(key));
        self.invalid || repeated || keys.iter().any(|(group, step)| !self.claims(group, step))
    }
}

/// The row a cohort entry stages: its explicit list's row, or the entry's own row.
pub(super) fn cohort_group(entry: &NativeEntry, policy: CohortPolicy) -> &'static str {
    match policy {
        CohortPolicy::Members(members) => members.first().map_or(entry.group, |(group, _)| *group),
        CohortPolicy::AtomicRow => entry.group,
    }
}

/// Every step, Python or native, that the declared inventory places in row `group`.
pub(super) fn row_steps<'a>(inventory: &'a [GroupSpec], group: &str) -> Vec<&'a str> {
    inventory
        .iter()
        .filter(|spec| spec.group == group)
        .flat_map(|spec| spec.segments.iter())
        .flat_map(|segment| match segment {
            SegmentSpec::Python { steps } => steps.iter().map(String::as_str).collect(),
            SegmentSpec::Native { step, .. } => vec![step.as_str()],
        })
        .collect()
}

/// The (group, step) keys of every registration that declares a ready receipt, or a captured
/// cadence, in a row where another registration declares the same setting. A row has one slot
/// of each, so every such declarer is refused and none wins, whatever the entries' order.
pub(super) fn contested_settings(entries: &[NativeEntry]) -> Vec<(&'static str, &'static str)> {
    let declarers: [fn(&NativeEntry) -> bool; 2] = [
        |entry| entry.ready.is_some(),
        |entry| entry.cadence.is_some(),
    ];
    let mut contested = Vec::new();
    for declares in declarers {
        for entry in entries.iter().filter(|entry| declares(entry)) {
            let row_declarers = entries
                .iter()
                .filter(|other| declares(other) && other.group == entry.group)
                .count();
            if row_declarers > 1 {
                contested.push((entry.group, entry.step));
            }
        }
    }
    contested
}

/// Plans every cohort the entries register, from the declared inventory, before anything
/// binds. A list naming a key its row lacks, a repeated key or a second row, a row the table
/// lacks, or a key two cohorts claim, makes the registration invalid.
pub(super) fn plan_cohorts<'a>(
    entries: &'a [NativeEntry],
    inventory: &'a [GroupSpec],
) -> Vec<Cohort<'a>> {
    let mut cohorts: Vec<Cohort<'a>> = Vec::new();
    for entry in entries {
        let Some(policy) = entry.cohort else {
            continue;
        };
        let group = cohort_group(entry, policy);
        if cohorts
            .iter()
            .any(|cohort| cohort.policy == policy && cohort.group == group)
        {
            continue;
        }
        let row_steps = row_steps(inventory, group);
        let (wanted, invalid) = match policy {
            CohortPolicy::Members(members) => {
                let wanted: Vec<(&str, &str)> = members.to_vec();
                let invalid = wanted.iter().enumerate().any(|(index, key)| {
                    key.0 != group || !row_steps.contains(&key.1) || wanted[..index].contains(key)
                });
                (wanted, invalid)
            }
            CohortPolicy::AtomicRow => {
                (row_steps.iter().map(|step| (group, *step)).collect(), false)
            }
        };
        let invalid = invalid || wanted.is_empty();
        cohorts.push(Cohort {
            policy,
            group,
            wanted,
            staged: Vec::new(),
            invalid,
        });
    }
    let overlaps: Vec<bool> = cohorts
        .iter()
        .enumerate()
        .map(|(index, cohort)| {
            cohorts.iter().enumerate().any(|(other_index, other)| {
                other_index != index && cohort.wanted.iter().any(|key| other.wanted.contains(key))
            })
        })
        .collect();
    for (cohort, overlap) in cohorts.iter_mut().zip(overlaps) {
        cohort.invalid |= overlap;
    }
    cohorts
}

/// Binds a valid cohort whose wanted members are all eligible and constructed, all in one
/// registry lock; otherwise the whole cohort stays with the worker under one fixed refusal.
pub(super) fn publish_cohort(registry: &Registry, cohort: Cohort<'_>) {
    let reason = if cohort.is_invalid() {
        Some(CohortRefusal::Invalid)
    } else if cohort.wanted.iter().any(|(group, step)| {
        !cohort
            .staged
            .iter()
            .any(|(entry, built)| built.is_some() && entry.group == *group && entry.step == *step)
    }) {
        Some(CohortRefusal::Incomplete)
    } else {
        None
    };
    if let Some(reason) = reason {
        tracing::warn!(
            target: "gobby.lifecycle",
            "periodic native cohort {} unbound: {}",
            cohort.group,
            reason.as_str()
        );
        registry.refuse_cohort(cohort.group, reason);
        return;
    }
    let members = cohort
        .staged
        .iter()
        .filter_map(|(entry, step)| step.as_ref().map(|step| (entry.step, Arc::clone(step))))
        .collect();
    if !registry.bind_cohort(cohort.group, members) {
        tracing::warn!(
            target: "gobby.lifecycle",
            "periodic native cohort {} unbound: the registry refused the binding",
            cohort.group
        );
        return;
    }
    for (entry, _) in &cohort.staged {
        publish_settings(registry, entry);
    }
}
