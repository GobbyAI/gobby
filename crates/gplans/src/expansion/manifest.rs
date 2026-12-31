use std::collections::{HashMap, HashSet};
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
use crate::structure_errors::{error_line, structural_errors};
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

/// Why a contract plan has no usable manifest.
#[derive(Debug)]
pub struct ManifestRefusal {
    /// Quotes untrusted plan text.
    pub message: String,
    /// The known lines of the plan file, in order.
    pub lines: Vec<usize>,
}

impl ManifestRefusal {
    fn structural(plan_path: &Path, errors: &[PlanStructureError<'_>]) -> Self {
        let mut lines: Vec<_> = errors.iter().filter_map(error_line).collect();
        lines.sort_unstable();
        lines.dedup();
        Self {
            message: structural_errors(plan_path, errors).join("\n"),
            lines,
        }
    }
}

impl From<String> for ManifestRefusal {
    fn from(message: String) -> Self {
        Self {
            message,
            lines: Vec::new(),
        }
    }
}

impl std::fmt::Display for ManifestRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

/// Prepares the candidate manifest without changing the source file.
pub fn prepare_contract_manifest(
    plan_path: &Path,
    plan_bytes: &[u8],
    plan_id_override: Option<&str>,
) -> Result<ContractManifest, ManifestRefusal> {
    let source = decode_plan(plan_bytes).map_err(|error| {
        ManifestRefusal::structural(plan_path, &[PlanStructureError::Decode(error)])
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
        .map_err(|errors| ManifestRefusal::structural(plan_path, &errors))?;
    if structure.has_manifest_entries {
        return Ok(ContractManifest::Existing);
    }
    if manifest_marker {
        return Err(format!("{}: missing manifest entries", plan_path.display()).into());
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
    // These errors name lines of the candidate, so the refusal carries none.
    validate_implementation_structure(plan_path, &bytes, plan_id_override)
        .map_err(|errors| structural_errors(plan_path, &errors).join("\n"))?;
    Ok(ContractManifest::Synthesized(bytes))
}

/// Build canonical entries from the plan and its reviewed per-deliverable routing.
pub fn derive_manifest_entries(
    structure: &PlanStructure<'_>,
    routing_decisions: &Map<String, Value>,
) -> Result<Vec<Value>, String> {
    let deliverables: Vec<_> = structure
        .sections
        .iter()
        .filter(|section| section.kind == PlanSectionKind::Deliverable)
        .collect();
    let ids: HashSet<_> = deliverables
        .iter()
        .map(|section| section.section_id)
        .collect();
    let mut unknown: Vec<_> = routing_decisions
        .keys()
        .map(String::as_str)
        .filter(|id| !ids.contains(id))
        .collect();
    unknown.sort_unstable();
    if !unknown.is_empty() {
        return Err(format!(
            "routing decisions reference unknown deliverables: {}",
            unknown.join(", ")
        ));
    }
    let graph = Plan::new(&structure.sections);
    let default_dependencies = deliverables
        .iter()
        .map(|section| {
            let refs = graph.dependency_refs(section);
            resolve_dependencies(
                &graph,
                section.section_id,
                refs.iter().map(|reference| Some(reference.as_str())),
                &[],
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let details: HashMap<_, _> = structure
        .details
        .sections
        .iter()
        .map(|detail| (detail.section_id, &detail.acceptance_items))
        .collect();
    let mut entries = Vec::with_capacity(structure.deliverable_count);
    let empty_routing = Map::new();
    for (section, defaults) in deliverables.into_iter().zip(default_dependencies) {
        let id = section.section_id;
        let decision = routing_decisions
            .get(id)
            .map(|value| routing_object(id, value))
            .transpose()?
            .unwrap_or(&empty_routing);
        let category = CATEGORY
            .captures(section.title)
            .and_then(|captures| captures.get(1))
            .map(|matched| matched.as_str())
            .filter(|category| is_expansion_category(category))
            .unwrap_or("code");
        let category = routing_string(decision, id, "category", false)?.unwrap_or(category);
        let task_type = routing_string(decision, id, "task_type", false)?.unwrap_or("feature");
        let dependencies = match decision.get("depends_on") {
            Some(value) => {
                let refs = value
                    .as_array()
                    .ok_or_else(|| invalid_routing(id, "depends_on"))?;
                resolve_dependencies(
                    &graph,
                    id,
                    refs.iter().map(Value::as_str),
                    &structure.sections,
                )?
            }
            None => defaults,
        };
        let tdd = decision
            .get("tdd")
            .map(|value| value.as_bool().ok_or_else(|| invalid_routing(id, "tdd")))
            .transpose()?
            .unwrap_or(matches!(category, "code" | "config"));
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
            "title": title, "category": category, "task_type": task_type, "depends_on": dependencies,
            "validation_criteria": validation, "labels": labels,
            "tdd": tdd, "source_section": id
        });
        if category == "code" {
            if decision.contains_key("assigned_agent") {
                return Err(format!(
                    "routing decision for {id:?}: assigned_agent is forbidden for category code; use implementation_domain"
                ));
            }
            let domain = routing_string(decision, id, "implementation_domain", true)?
                .unwrap_or_else(|| {
                    let signals = std::iter::once(section.title)
                        .chain([title, validation.as_str()])
                        .chain(acceptance.iter().map(|item| item.artifact_ref.as_str()))
                        .collect::<Vec<_>>()
                        .join(" ");
                    implementation_domain(&structure.lines, section, &signals)
                });
            entry["implementation_domain"] = json!(domain);
        } else {
            if decision.contains_key("implementation_domain") {
                return Err(format!(
                    "routing decision for {id:?}: implementation_domain is forbidden for category {category}; use assigned_agent"
                ));
            }
            if let Some(agent) = routing_string(decision, id, "assigned_agent", true)? {
                entry["assigned_agent"] = json!(agent);
            }
        }
        entries.push(entry);
    }
    Ok(entries)
}

fn routing_object<'a>(id: &str, value: &'a Value) -> Result<&'a Map<String, Value>, String> {
    let decision = value
        .as_object()
        .ok_or_else(|| format!("routing decision for {id:?} must be an object"))?;
    let mut unsupported: Vec<_> = decision
        .keys()
        .map(String::as_str)
        .filter(|field| {
            !matches!(
                *field,
                "category"
                    | "task_type"
                    | "depends_on"
                    | "tdd"
                    | "implementation_domain"
                    | "assigned_agent"
            )
        })
        .collect();
    unsupported.sort_unstable();
    if !unsupported.is_empty() {
        return Err(format!(
            "routing decision for {id:?} has unsupported fields: {}",
            unsupported.join(", ")
        ));
    }
    Ok(decision)
}

fn routing_string<'a>(
    decision: &'a Map<String, Value>,
    id: &str,
    field: &str,
    nullable: bool,
) -> Result<Option<&'a str>, String> {
    decision
        .get(field)
        .filter(|value| !(nullable && value.is_null()))
        .map(|value| {
            value
                .as_str()
                .filter(|text| !text.is_empty())
                .ok_or_else(|| invalid_routing(id, field))
        })
        .transpose()
}

fn invalid_routing(id: &str, field: &str) -> String {
    format!("routing decision for {id:?} has invalid {field}")
}

fn resolve_dependencies<'a, 'r>(
    graph: &Plan<'_, 'a>,
    id: &str,
    references: impl Iterator<Item = Option<&'r str>>,
    phase_sections: &[PlanSection<'_>],
) -> Result<Vec<&'a str>, String> {
    let mut dependencies = Vec::new();
    for reference in references {
        let reference = reference
            .filter(|text| !text.is_empty())
            .ok_or_else(|| format!("empty dependency reference in section {id:?}"))?;
        let candidates = graph.resolve(reference);
        if candidates.is_empty() {
            if reference.strip_prefix('P').is_some_and(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
            }) && phase_sections
                .iter()
                .any(|section| section.section_id == reference)
            {
                return Err(format!(
                    "phase dependency {reference:?} in section {id:?} has no deliverable sections"
                ));
            }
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
    Ok(dependencies)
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
