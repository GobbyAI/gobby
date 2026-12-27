use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::document::{
    PlanAcceptanceItem, PlanArtifactKind, PlanKind, PlanManifestEntry, PlanSection,
    collect_draft_manifest,
};
use crate::semantic_lint::collect_target_inventory;
use crate::semantic_lint::ordering::{Plan, without_dependencies};
use crate::structure_errors::structural_errors;
use crate::validation::validate_implementation_structure;

static PHASE_ROOT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*\((#\d+)\)\s*\z").expect("valid phase root pattern"));
static CATEGORY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\[category:\s*[a-z_]+\]").expect("valid category pattern"));

const PHASE_ENTRY_CRITERION: &str = concat!(
    "TDD-required leaves provide red, green, refactor/final-green, ",
    "exact command, test-quality evidence, and test-types audit ",
    "(mypy ratchet) evidence for Python test changes."
);
pub(super) const AGENT_SELECTION_MARKER: &str = concat!(
    "## Agent Selection\nUnassigned: no unique enabled spawn definition matches ",
    "the category and domain. Choose an assigned_agent explicitly or update ",
    "definition routing declarations."
);
const TDD_EVIDENCE: &str = concat!(
    "TDD evidence required:\n",
    "- Red evidence: test-attributed assertion/panic, pytest ",
    "`Failed: DID NOT RAISE` or `pytest.fail()` (never a top-level ",
    "placeholder reached before a conditional or application call, ",
    "or `Failed: Timeout`), or test-body `*Error`/`*Exception` output ",
    "captured before implementation (including bare `NotImplementedError` ",
    "after a stub edit).\n",
    "- Green evidence: minimal implementation made the new test pass.\n",
    "- Refactor/final-green evidence: final validation after cleanup.\n",
    "- Exact test command used for red and green/final checks.\n",
    "- Test-quality audit output for supported touched test paths; ",
    "outside Gobby, unsupported-language warnings must be paired ",
    "with focused repo-native validation."
);

/// Inputs from the captured plan bytes and parent task. Agent selection uses the
/// caller's installed registry snapshot.
pub struct ContractCompileInput<'a> {
    pub markdown: &'a str,
    pub plan_path: &'a Path,
    pub parent_task_id: &'a str,
    pub parent_title: &'a str,
    pub parent_description: &'a str,
    pub tdd_skills: &'a [String],
}

/// Build a compiled spec from an implementation plan and its task manifest.
pub fn compile_contract_spec(
    input: ContractCompileInput<'_>,
    select_agent: impl Fn(&PlanManifestEntry) -> Option<String>,
) -> Result<Value, String> {
    let structure =
        validate_implementation_structure(input.plan_path, input.markdown.as_bytes(), None)
            .map_err(|errors| structural_errors(input.plan_path, &errors).join("\n"))?;
    compile_contract_structure(input, &structure, |entry| {
        entry.assigned_agent.clone().or_else(|| select_agent(entry))
    })
}

/// Compile an implementation structure already checked by the caller.
pub fn compile_contract_structure(
    input: ContractCompileInput<'_>,
    structure: &crate::validation::PlanStructure<'_>,
    select_agent: impl Fn(&PlanManifestEntry) -> Option<String>,
) -> Result<Value, String> {
    let manifest = collect_draft_manifest(&structure.lines, PlanKind::Implementation);
    if manifest.entries.is_empty() {
        return Err("The implementation plan has no task manifest entries".to_owned());
    }
    let sections: HashMap<_, _> = structure
        .sections
        .iter()
        .map(|section| (section.section_id, section))
        .collect();
    let details: HashMap<_, _> = structure
        .details
        .sections
        .iter()
        .map(|detail| (detail.section_id, detail))
        .collect();
    let graph = Plan::new(&structure.sections);
    let mut group_index = HashMap::new();
    let mut groups: Vec<_> = Vec::new();
    for entry in &manifest.entries {
        let section = sections[entry.source_section.as_str()];
        let phase = graph.phase(section);
        let index = *group_index
            .entry(phase.map(|p| p.section_id))
            .or_insert_with(|| {
                let index = groups.len();
                groups.push((phase, Vec::new()));
                index
            });
        groups[index].1.push(entry);
    }

    let multiple_phases = groups.len() > 1;
    let mut phases = Vec::new();
    let mut tasks = Vec::new();
    for (section, entries) in groups {
        let (phase_id, mut phase, phase_root) = phase_spec(section, &input);
        let mut task_ids = Vec::new();
        for entry in entries {
            let section = sections[entry.source_section.as_str()];
            let detail = details[section.section_id];
            let mut blockers = graph.external_refs(section);
            if let Some(root) = phase_root.filter(|_| multiple_phases) {
                blockers.retain(|reference| reference != root);
            }
            let assigned = select_agent(entry);
            let mut leaf = leaf_spec(
                entry,
                section,
                &detail.acceptance_items,
                &structure.lines,
                &phase_id,
                assigned,
                input.tdd_skills,
            );
            leaf["external_blocked_by"] = json!(blockers);
            tasks.push(leaf);
            task_ids.push(leaf_id(section.section_id));
        }
        phase["task_ids"] = json!(task_ids);
        phases.push(phase);
    }
    let mut seen = HashSet::new();
    let dependencies: Vec<_> = manifest
        .entries
        .iter()
        .flat_map(|entry| {
            entry
                .depends_on
                .iter()
                .map(move |blocker| (entry.source_section.as_str(), blocker.as_str()))
        })
        .filter(|edge| seen.insert(*edge))
        .map(|(dependent, blocker)| {
            json!({
                "task_id": leaf_id(dependent), "depends_on": leaf_id(blocker)
            })
        })
        .collect();

    let mut deferrals = Vec::new();
    for section in &structure.sections {
        let Some(deferral) = details
            .get(section.section_id)
            .and_then(|detail| detail.deferral.as_ref())
        else {
            continue;
        };
        let mut dependencies = Vec::new();
        for reference in graph.dependency_refs(section) {
            let resolved = graph.resolve(&reference);
            if resolved.is_empty() {
                return Err(format!(
                    "deferred section {:?} depends on {:?}, which does not resolve to a deliverable section or a phase with deliverables",
                    section.section_id, reference
                ));
            }
            for resolved in resolved {
                if !dependencies.contains(&resolved) {
                    dependencies.push(resolved);
                }
            }
        }
        let uncategorized = CATEGORY.replace_all(section.title, "");
        let title = without_dependencies(&uncategorized)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let items: Vec<_> = deferral
            .original_acceptance_ids
            .iter()
            .map(|id| {
                json!({"item_id": id, "prose": id, "artifact_kind": "behavior", "artifact_ref": id})
            })
            .collect();
        deferrals.push(json!({
            "section_id": section.section_id,
            "title": title,
            "task_ref": deferral.task_ref,
            "depends_on": dependencies,
            "reason": deferral.reason,
            "owner": deferral.owner,
            "original_acceptance_items": items,
            "external_blocked_by": graph.external_refs(section)
        }));
    }

    Ok(json!({
        "version": 1,
        "parent_task_id": input.parent_task_id,
        "plan_file": input.plan_path.to_string_lossy(),
        "phases": phases,
        "tasks": tasks,
        "dependencies": dependencies,
        "execution_groups": [],
        "deferrals": deferrals,
        "contract_plan": true,
        "plan_id": structure.plan_id,
        "deliverable_count": manifest.entries.len(),
        "tdd_mode": "skill_backed"
    }))
}

fn phase_spec<'a>(
    section: Option<&PlanSection<'a>>,
    input: &ContractCompileInput<'_>,
) -> (String, Value, Option<&'a str>) {
    let mut root = None;
    let (id, number, title, summary) = match section {
        Some(section) => {
            let number = section.section_id[1..].trim_start_matches('0');
            let number = if number.is_empty() { "0" } else { number };
            let mut title = section.title;
            if let Some(captures) = PHASE_ROOT.captures(title) {
                title = &title[..captures.get(0).expect("full capture").start()];
                root = captures.get(1).map(|capture| capture.as_str());
            }
            (
                format!("phase-{}", section.section_id.to_lowercase()),
                number,
                title,
                title,
            )
        }
        None => (
            "phase-1".to_owned(),
            "1",
            input.parent_title,
            input.parent_description,
        ),
    };
    let mut value = json!({
        "id": id,
        "title": format!("P{number}: {title}"),
        "summary": summary,
        "test_intent": {
            "summary": format!("Validate Phase {number} leaves with focused evidence."),
            "behaviors": [],
            "suggested_test_files": [],
            "entry_criteria": [PHASE_ENTRY_CRITERION]
        }
    });
    if let Some(root) = root {
        value["root_task_ref"] = json!(root);
    }
    (id, value, root)
}

fn leaf_id(section_id: &str) -> String {
    format!("{section_id}::single")
}

fn leaf_spec(
    entry: &PlanManifestEntry,
    section: &PlanSection<'_>,
    acceptance: &[PlanAcceptanceItem<'_>],
    lines: &[&str],
    phase_id: &str,
    assigned_agent: Option<String>,
    tdd_skills: &[String],
) -> Value {
    let (heading, end) = section.source_span;
    let body = lines[heading..end]
        .iter()
        .take_while(|line| line.trim() != "**Acceptance:**")
        .filter(|line| {
            let trimmed = line.trim();
            !(trimmed.starts_with("`kind:") && trimmed.ends_with('`'))
        })
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    let id = leaf_id(section.section_id);
    let mut description = format!("Plan section `{}`.\n\n{}", section.section_id, body.trim());
    description.truncate(description.trim_end().len());
    let mut affected_files = collect_target_inventory(lines, section);
    let mut validation = vec![entry.validation_criteria.trim().to_owned()];
    if !acceptance.is_empty() {
        description.push_str("\n\nAcceptance items:");
        validation.push("Acceptance artifacts:".to_owned());
    }
    for item in acceptance {
        use std::fmt::Write as _;
        let _ = write!(description, "\n- {}: {}", item.item_id, item.prose);
        let text = match item.artifact_kind {
            PlanArtifactKind::Behavior => {
                format!("behavior: \"{}\"", item.artifact_ref.replace('`', ""))
            }
            PlanArtifactKind::File => {
                affected_files.insert(item.artifact_ref.clone());
                format!("file: `{}`", item.artifact_ref)
            }
            PlanArtifactKind::Test => {
                affected_files.insert(item.artifact_ref.clone());
                format!("test: `{}`", item.artifact_ref)
            }
            PlanArtifactKind::Symbol => format!("symbol: `{}`", item.artifact_ref),
        };
        validation.push(format!("- {}: {text}", item.item_id));
    }
    if assigned_agent.is_none() && !description.contains("## Agent Selection") {
        description.push_str("\n\n");
        description.push_str(AGENT_SELECTION_MARKER);
    }
    let mut labels = entry.labels.clone();
    let additional_skills = if entry.tdd {
        labels.push("tdd:required".to_owned());
        validation.push(TDD_EVIDENCE.to_owned());
        tdd_skills
    } else {
        &[]
    };
    validation.retain(|line| !line.is_empty());
    json!({
        "id": id, "task_id": id, "phase_id": phase_id, "title": entry.title,
        "description": description, "priority": 2, "task_type": entry.task_type,
        "category": entry.category, "validation": validation.join("\n"),
        "affected_files": affected_files, "labels": labels, "assigned_agent": assigned_agent,
        "implementation_domain": entry.implementation_domain, "additional_skills": additional_skills,
        "tdd_required": entry.tdd, "source_section_id": section.section_id
    })
}
