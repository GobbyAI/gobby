use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::document::{
    PlanKind, PlanSection, PlanSectionKind, collect_section_outline, compute_fence_mask,
    decode_plan, is_expansion_category,
};
use crate::semantic_lint::collect_target_inventory;
use crate::semantic_lint::ordering::Plan;
use crate::structure_errors::structural_errors;
use crate::validation::{PlanStructure, PlanStructureError, validate_implementation_structure};

static CATEGORY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[category:\s*([a-z_]+)\]").expect("valid category annotation"));
static TITLE_ANNOTATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\s*(?:\[category:[^\]]+\]|\(depends:[^)]+\))").expect("valid title annotation")
});
static FRONTEND_SIGNAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(?:accessibility|browser|client|component|css|eslint|frontend|lighthouse|",
        r"next\.?js|playwright|react|routing|storybook|svelte|ui|vite|vue|webpack)\b"
    ))
    .expect("valid frontend signals")
});
static BACKEND_SIGNAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(?:api|backend|cache|database|daemon|endpoint|migration|model|postgres|",
        r"queue|schema|server|service|storage|worker)\b"
    ))
    .expect("valid backend signals")
});

/// The in-memory result of inspecting a plan for contract compilation.
#[derive(Debug, PartialEq, Eq)]
pub enum ContractManifest {
    Legacy,
    Existing,
    Synthesized(Vec<u8>),
}

/// Prepares the candidate manifest without changing the source file.
pub fn prepare_contract_manifest(
    plan_path: &Path,
    plan_bytes: &[u8],
    plan_id_override: Option<&str>,
) -> Result<ContractManifest, String> {
    let source = decode_plan(plan_bytes).map_err(|error| {
        structural_errors(plan_path, &[PlanStructureError::Decode(error)]).join("\n")
    })?;
    let outline = collect_section_outline(&source.lines, PlanKind::Implementation);
    let (fenced, _) = compute_fence_mask(&source.lines);
    let contract_marker = |kind| {
        source.lines.iter().zip(&fenced).any(|(line, fenced)| {
            !fenced
                && line
                    .trim()
                    .strip_prefix("`kind:")
                    .and_then(|value| value.strip_suffix('`'))
                    .is_some_and(|value| value.trim() == kind)
        })
    };
    let manifest_marker = contract_marker("manifest")
        || outline
            .sections
            .iter()
            .any(|section| section.kind == PlanSectionKind::Manifest);
    let has_deliverables = outline
        .sections
        .iter()
        .any(|section| section.kind == PlanSectionKind::Deliverable);
    if !manifest_marker && !has_deliverables && !contract_marker("deliverable") {
        return Ok(ContractManifest::Legacy);
    }

    let structure = validate_implementation_structure(plan_path, plan_bytes, plan_id_override)
        .map_err(|errors| structural_errors(plan_path, &errors).join("\n"))?;
    if structure.has_manifest_entries {
        return Ok(ContractManifest::Existing);
    }
    if manifest_marker {
        return Err(format!("{}: missing manifest entries", plan_path.display()));
    }
    let entries = derive_manifest_entries(&structure, &Map::new())?;
    let yaml = serde_yaml::to_string(&entries)
        .map_err(|error| format!("Could not encode the synthesized task manifest: {error}"))?;
    let body = std::str::from_utf8(plan_bytes).expect("plan decoding validated UTF-8");
    let bytes = format!(
        "{}\n\n## M1 Task Manifest\n`kind: manifest`\n\n```yaml\n{}\n```\n",
        body.trim_end(),
        yaml.trim_end()
    )
    .into_bytes();
    validate_implementation_structure(plan_path, &bytes, plan_id_override)
        .map_err(|errors| structural_errors(plan_path, &errors).join("\n"))?;
    Ok(ContractManifest::Synthesized(bytes))
}

pub fn derive_manifest_entries(
    structure: &PlanStructure<'_>,
    _routing_decisions: &Map<String, Value>,
) -> Result<Vec<Value>, String> {
    let graph = Plan::new(&structure.sections);
    let details: HashMap<_, _> = structure
        .details
        .sections
        .iter()
        .map(|detail| (detail.section_id, &detail.acceptance_items))
        .collect();
    let mut entries = Vec::with_capacity(structure.deliverable_count);
    for section in structure
        .sections
        .iter()
        .filter(|section| section.kind == PlanSectionKind::Deliverable)
    {
        let id = section.section_id;
        let mut dependencies = Vec::new();
        for reference in graph.dependency_refs(section) {
            let candidates = graph.resolve(&reference);
            if candidates.is_empty() {
                return Err(format!(
                    "unknown dependency reference {reference:?} in section {id:?}"
                ));
            }
            for dependency in candidates {
                if dependency == id {
                    return Err(format!("section {id:?} cannot depend on itself"));
                }
                if !dependencies.contains(&dependency) {
                    dependencies.push(dependency);
                }
            }
        }
        let category = CATEGORY
            .captures(section.title)
            .and_then(|captures| captures.get(1))
            .map(|matched| matched.as_str())
            .filter(|category| is_expansion_category(category))
            .unwrap_or("code");
        let title = TITLE_ANNOTATION.replace_all(section.title, "");
        let title = if title.trim().is_empty() {
            id
        } else {
            title.trim()
        };
        let acceptance = details[id];
        let validation = acceptance
            .iter()
            .map(|item| format!("{}: {}", item.item_id, item.prose))
            .collect::<Vec<_>>()
            .join("\n");
        let labels: Vec<_> = acceptance
            .iter()
            .map(|item| format!("covers:{}:{id}:{}", structure.plan_id, item.item_id))
            .collect();
        let mut entry = json!({
            "title": title, "category": category, "task_type": "feature", "depends_on": dependencies,
            "validation_criteria": validation, "labels": labels,
            "tdd": matches!(category, "code" | "config"), "source_section": id
        });
        if category == "code" {
            let signals = std::iter::once(section.title)
                .chain([title, validation.as_str()])
                .chain(acceptance.iter().map(|item| item.artifact_ref.as_str()))
                .collect::<Vec<_>>()
                .join(" ");
            entry["implementation_domain"] =
                json!(implementation_domain(&structure.lines, section, &signals));
        }
        entries.push(entry);
    }
    Ok(entries)
}

fn implementation_domain(lines: &[&str], section: &PlanSection<'_>, signals: &str) -> &'static str {
    let mut frontend = false;
    let mut backend = false;
    for target in collect_target_inventory(lines, section) {
        if target.starts_with("web/") || target.starts_with("crates/gclient/") {
            frontend = true;
        } else if target.starts_with("src/gobby/") || target.starts_with("crates/") {
            backend = true;
        }
    }
    if !frontend && !backend {
        frontend = FRONTEND_SIGNAL.is_match(signals);
        backend = BACKEND_SIGNAL.is_match(signals);
    }
    match (frontend, backend) {
        (true, true) => "fullstack",
        (true, false) => "frontend",
        _ => "backend",
    }
}
