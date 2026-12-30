//! Plan-wide lints over the deliverable dependency graph: dependency references resolve,
//! deliverables sharing a target file are ordered, and derived carrier files ride along with
//! the files they derive from. Ported from Python's `gobby.plans.semantic_lint` and the
//! dependency helpers of `gobby.plans.manifest_emitter`.
//!
//! Sections are keyed by id as Python's dicts key them: a later section with a repeated id
//! replaces an earlier one in every by-id lookup.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use crate::document::{PlanSection, PlanSectionKind};

use super::delete_lines::{parse_delete_lines_proof, py_str_repr};
use super::inventory::py_strip;
use super::{
    SemanticLintDetails, SemanticLintIssue, collect_strict_target_inventory, target_block_lines,
};

/// Python's `\(depends:\s*(?P<depends>[^)]+)\)` with `re.IGNORECASE`; `\s` adds U+001C..U+001F.
static SECTION_DEPENDS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i:\(depends:)[\s\x1c-\x1f]*([^)]+)\)").expect("valid depends pattern")
});
/// Python's `^P\d+$` and `^#\d+$` (`\d` is any Unicode decimal digit). Refs are stripped and
/// section ids are single-line, so `$` never meets a trailing newline.
static PHASE_REF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\AP\d+\z").expect("valid phase ref pattern"));
static EXTERNAL_TASK_REF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A#\d+\z").expect("valid task ref pattern"));

const SCHEMA_TRIGGER_PREFIX: &str = "crates/gcore/assets/schema/migrations/";
const SCHEMA_TRIGGER_PATHS: [&str; 2] = [
    "crates/gcore/assets/schema/baseline.sql",
    "crates/gcore/src/schema/assets.rs",
];
const SCHEMA_DERIVED_CARRIERS: &[&str] = &[
    "crates/gcore/assets/schema/catalog.manifest.json",
    "crates/gcore/src/grant/bundle.rs",
    "crates/gcore/tests/schema_contract.rs",
    "crates/gdaemon/tests/cli_contract.rs",
    "src/gobby/storage/schema_expected_identity.json",
];
const CONFIG_REGISTRY_PATH: &str = "crates/gcore/assets/config/runtime_config_registry.json";
const CONFIG_CONTRACT_PATH: &str = "crates/gcore/assets/config/runtime_config_contract.json";
const CONFIG_DERIVED_CARRIERS: &[&str] = &[CONFIG_CONTRACT_PATH, CONFIG_REGISTRY_PATH];
const CONFIG_REGISTRY_DERIVED_CARRIERS: &[&str] = &[
    CONFIG_CONTRACT_PATH,
    "crates/gruntime/assets/runtime_config_validation.json",
    "docs/guides/configuration-keys.md",
];

/// `(depends: ...)` references of deliverable and deferred sections that resolve to no
/// deliverable section and no phase with deliverables.
pub fn lint_dependency_resolution(sections: &[PlanSection<'_>]) -> Vec<SemanticLintIssue> {
    let plan = Plan::new(sections);
    // A deferred section may name the leaves that gate it. Its refs resolve under the
    // deliverable rules; the deferred section itself is never a target.
    let deferred = sections
        .iter()
        .filter(|section| section.kind == PlanSectionKind::Deferred);
    let mut issues = Vec::new();
    for section in plan.deliverables.iter().copied().chain(deferred) {
        for reference in plan.dependency_refs(section) {
            if !plan.resolve(&reference).is_empty() {
                continue;
            }
            issues.push(SemanticLintIssue {
                code: "unresolved-dependency",
                section_id: section.section_id.to_owned(),
                message: format!(
                    "dependency reference {} does not resolve to a deliverable section or a \
                     phase with deliverables",
                    py_str_repr(&reference)
                ),
                line: Some(section.source_span.0),
                details: SemanticLintDetails::UnresolvedDependency { reference },
            });
        }
    }
    issues
}

/// Deliverables whose strict Targets share a file but have no dependency path between them,
/// or that target a file before the `delete-lines` proof binding its base.
pub fn lint_shared_target_ordering(
    lines: &[&str],
    sections: &[PlanSection<'_>],
) -> Vec<SemanticLintIssue> {
    let plan = Plan::new(sections);
    let mut graph = plan.graph();
    let mut sections_by_file: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut proof_owners: HashMap<String, HashSet<usize>> = HashMap::new();
    for section in &plan.deliverables {
        let node = plan.node(section.section_id);
        for file_path in collect_strict_target_inventory(lines, section) {
            let owners = sections_by_file.entry(file_path).or_default();
            if !owners.contains(&node) {
                owners.push(node);
            }
        }
        for line in target_block_lines(lines, section) {
            if let Ok(proof) = parse_delete_lines_proof(line) {
                proof_owners.entry(proof.path).or_default().insert(node);
            }
        }
    }

    let mut issues = Vec::new();
    for (file_path, nodes) in &sections_by_file {
        let owners = proof_owners.get(file_path);
        for (index, &first) in nodes.iter().enumerate() {
            for &second in &nodes[index + 1..] {
                // A delete-lines proof binds the base bytes, so every other owner must follow it.
                let late =
                    [(first, second), (second, first)]
                        .into_iter()
                        .find(|&(owner, other)| {
                            owners.is_some_and(|owners| owners.contains(&owner))
                                && !graph.has_path(other, owner)
                        });
                if late.is_none()
                    && (graph.has_path(first, second) || graph.has_path(second, first))
                {
                    continue;
                }
                let (first_id, second_id) = (plan.ids[first], plan.ids[second]);
                let message = match late {
                    Some((owner, other)) => format!(
                        "section {} targets {file_path} before the delete-lines proof in section \
                         {} binds its base",
                        plan.ids[other], plan.ids[owner]
                    ),
                    None => format!(
                        "sections {first_id} and {second_id} both target {file_path} but have no \
                         dependency path between them"
                    ),
                };
                issues.push(SemanticLintIssue {
                    code: "shared-target-ordering",
                    section_id: second_id.to_owned(),
                    message,
                    line: Some(plan.last[second].source_span.0),
                    details: SemanticLintDetails::SharedTargetOrdering {
                        file_path: file_path.clone(),
                        sections: [first_id.to_owned(), second_id.to_owned()],
                    },
                });
            }
        }
    }
    issues
}

/// Deliverables targeting a file with derived carriers that no deliverable at or after them
/// targets.
pub fn lint_derived_carriers(
    lines: &[&str],
    sections: &[PlanSection<'_>],
) -> Vec<SemanticLintIssue> {
    let plan = Plan::new(sections);
    let mut targets: Vec<BTreeSet<String>> = vec![BTreeSet::new(); plan.ids.len()];
    // Python keys targets by id, so the last deliverable with an id supplies them.
    for section in &plan.deliverables {
        targets[plan.node(section.section_id)] = collect_strict_target_inventory(lines, section);
    }
    let graph = plan.graph();
    // For each carrier, the nodes that target it or that some node targeting it depends on:
    // a node is eligible for a section when it is that section or depends on it.
    let mut covered: HashMap<&'static str, Vec<bool>> = HashMap::new();

    let mut issues = Vec::new();
    for section in &plan.deliverables {
        let node = plan.node(section.section_id);
        // Groups in first-trigger order; Python's order here follows frozenset hashing.
        let mut groups: Vec<(&'static [&'static str], Vec<&str>)> = Vec::new();
        for target in &targets[node] {
            let required = required_derived_carriers(target);
            if required.is_empty() {
                continue;
            }
            match groups
                .iter_mut()
                .find(|(carriers, _)| *carriers == required)
            {
                Some((_, triggers)) => triggers.push(target),
                None => groups.push((required, vec![target.as_str()])),
            }
        }
        for (required, triggers) in groups {
            let mut missing: Vec<&str> = required
                .iter()
                .copied()
                .filter(|carrier| {
                    !covered
                        .entry(carrier)
                        .or_insert_with(|| graph.covering(&targets, carrier))[node]
                })
                .collect();
            if missing.is_empty() {
                continue;
            }
            missing.sort_unstable();
            issues.push(SemanticLintIssue {
                code: "derived-carriers",
                section_id: section.section_id.to_owned(),
                message: format!(
                    "targets {} require derived carrier Targets in the same or a dependent \
                     deliverable: {}",
                    triggers.join(", "),
                    missing.join(", ")
                ),
                line: Some(section.source_span.0),
                details: SemanticLintDetails::DerivedCarriers {
                    triggers: triggers.iter().map(|&trigger| trigger.to_owned()).collect(),
                    missing_carriers: missing.iter().map(|&carrier| carrier.to_owned()).collect(),
                },
            });
        }
    }
    issues
}

fn required_derived_carriers(file_path: &str) -> &'static [&'static str] {
    if file_path.starts_with(SCHEMA_TRIGGER_PREFIX) || SCHEMA_TRIGGER_PATHS.contains(&file_path) {
        return SCHEMA_DERIVED_CARRIERS;
    }
    if file_path == CONFIG_REGISTRY_PATH {
        return CONFIG_REGISTRY_DERIVED_CARRIERS;
    }
    // Python's `_suffix`: from the last dot anywhere in the path, lowercased.
    let suffix = file_path.rfind('.').map_or("", |index| &file_path[index..]);
    if file_path.starts_with("src/gobby/config/") && suffix.to_lowercase() == ".py" {
        return CONFIG_DERIVED_CARRIERS;
    }
    &[]
}

/// The plan's deliverables, with dense node numbers for their distinct ids.
pub(crate) struct Plan<'s, 'a> {
    by_id: HashMap<&'a str, &'s PlanSection<'a>>,
    deliverables: Vec<&'s PlanSection<'a>>,
    ids: Vec<&'a str>,
    /// The last deliverable carrying each node's id.
    last: Vec<&'s PlanSection<'a>>,
    nodes: HashMap<&'a str, usize>,
    by_phase: HashMap<&'a str, Vec<&'a str>>,
}

impl<'s, 'a> Plan<'s, 'a> {
    pub(crate) fn new(sections: &'s [PlanSection<'a>]) -> Self {
        let by_id: HashMap<&'a str, &'s PlanSection<'a>> = sections
            .iter()
            .map(|section| (section.section_id, section))
            .collect();
        let deliverables: Vec<&'s PlanSection<'a>> = sections
            .iter()
            .filter(|section| section.kind == PlanSectionKind::Deliverable)
            .collect();
        let mut ids = Vec::new();
        let mut last: Vec<&'s PlanSection<'a>> = Vec::new();
        let mut nodes = HashMap::new();
        let mut by_phase: HashMap<&'a str, Vec<&'a str>> = HashMap::new();
        for section in &deliverables {
            let node = *nodes.entry(section.section_id).or_insert_with(|| {
                ids.push(section.section_id);
                last.push(*section);
                ids.len() - 1
            });
            last[node] = *section;
            if let Some(phase) = phase_parent_id(section, &by_id) {
                by_phase.entry(phase).or_default().push(section.section_id);
            }
        }
        Self {
            by_id,
            deliverables,
            ids,
            last,
            nodes,
            by_phase,
        }
    }

    fn node(&self, section_id: &str) -> usize {
        self.nodes[section_id]
    }

    /// A section's in-plan refs, then those inherited from its headings up to its phase,
    /// without repeats; cross-plan `#N` refs are excluded.
    pub(crate) fn dependency_refs(&self, section: &PlanSection<'a>) -> Vec<String> {
        let mut refs = self.heading_refs(section);
        refs.retain(|reference| !EXTERNAL_TASK_REF.is_match(reference));
        refs
    }

    pub(crate) fn external_refs(&self, section: &PlanSection<'a>) -> Vec<String> {
        let mut refs = self.heading_refs(section);
        refs.retain(|reference| EXTERNAL_TASK_REF.is_match(reference));
        refs
    }

    pub(crate) fn phase(&self, section: &PlanSection<'a>) -> Option<&'s PlanSection<'a>> {
        phase_parent_id(section, &self.by_id).and_then(|id| self.by_id.get(id).copied())
    }

    fn heading_refs(&self, section: &PlanSection<'a>) -> Vec<String> {
        let mut refs = section_dependencies(section.title);
        let mut current = section;
        while let Some(parent_id) = current.parent_id {
            let Some(parent) = self.by_id.get(parent_id) else {
                break;
            };
            for reference in section_dependencies(parent.title) {
                if !refs.contains(&reference) {
                    refs.push(reference);
                }
            }
            if PHASE_REF.is_match(parent.section_id) {
                break;
            }
            current = parent;
        }
        refs
    }

    /// The deliverable ids one ref names; empty when it resolves to nothing.
    pub(crate) fn resolve(&self, reference: &str) -> Vec<&'a str> {
        if let Some((&id, _)) = self.nodes.get_key_value(reference) {
            return vec![id];
        }
        if PHASE_REF.is_match(reference) {
            return self.by_phase.get(reference).cloned().unwrap_or_default();
        }
        Vec::new()
    }

    fn graph(&self) -> Graph {
        let mut edges: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); self.ids.len()];
        for section in &self.deliverables {
            let node = self.node(section.section_id);
            for reference in self.dependency_refs(section) {
                for id in self.resolve(&reference) {
                    let target = self.node(id);
                    if target != node {
                        edges[node].insert(target);
                    }
                }
            }
        }
        Graph {
            edges: edges
                .into_iter()
                .map(|targets| targets.into_iter().collect())
                .collect(),
            reach: HashMap::new(),
        }
    }
}

pub(crate) fn without_dependencies(title: &str) -> std::borrow::Cow<'_, str> {
    SECTION_DEPENDS.replace_all(title, "")
}

fn section_dependencies(title: &str) -> Vec<String> {
    SECTION_DEPENDS
        .captures(title)
        .map(|captures| {
            captures[1]
                .split(',')
                .map(py_strip)
                .filter(|part| !part.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn phase_parent_id<'a>(
    section: &PlanSection<'a>,
    by_id: &HashMap<&'a str, &PlanSection<'a>>,
) -> Option<&'a str> {
    let mut current = section;
    while let Some(parent_id) = current.parent_id {
        let parent = by_id.get(parent_id)?;
        if PHASE_REF.is_match(parent.section_id) {
            return Some(parent.section_id);
        }
        current = parent;
    }
    None
}

/// Dependency edges between deliverable nodes, with reachability cached per queried start.
/// Each cached set holds one flag per node, so the cache never exceeds nodes squared.
struct Graph {
    edges: Vec<Vec<usize>>,
    reach: HashMap<usize, Vec<bool>>,
}

impl Graph {
    /// Whether `target` is reachable from `start` over one or more dependency edges.
    fn has_path(&mut self, start: usize, target: usize) -> bool {
        let edges = &self.edges;
        self.reach
            .entry(start)
            .or_insert_with(|| reachable(edges, edges[start].iter().copied()))[target]
    }

    /// Nodes that target `carrier` or that a node targeting it depends on, transitively.
    fn covering(&self, targets: &[BTreeSet<String>], carrier: &str) -> Vec<bool> {
        let sources: Vec<usize> = (0..self.edges.len())
            .filter(|&node| targets[node].contains(carrier))
            .collect();
        let mut seen = reachable(&self.edges, sources.iter().copied());
        for node in sources {
            seen[node] = true;
        }
        seen
    }
}

/// Every node reached from `starts` (the starts included) by an iterative depth-first walk;
/// each node is expanded at most once, so cycles terminate.
fn reachable(edges: &[Vec<usize>], starts: impl Iterator<Item = usize>) -> Vec<bool> {
    let mut seen = vec![false; edges.len()];
    let mut pending: Vec<usize> = starts.collect();
    while let Some(node) = pending.pop() {
        if !seen[node] {
            seen[node] = true;
            pending.extend(edges[node].iter().copied());
        }
    }
    seen
}
