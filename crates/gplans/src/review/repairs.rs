use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};
use similar::TextDiff;

use crate::document::{PlanSection, PlanSectionKind, compute_fence_mask};
use crate::semantic_lint::ordering::{Plan, without_dependencies};
use crate::symbol_targets::{parse_symbol_targets, parse_target_line};
use crate::validation::{PlanStructure, validate_implementation_structure};

use super::{EvidenceError, build_section_manifest};

static TARGET_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*targets?\s*:").unwrap());
static BULLET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(?:[-*+]|\d+[.)])\s+").unwrap());
static ACCEPTANCE_BULLET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\s*)-\s+[A-Za-z0-9]+(?:\.[A-Za-z0-9]+)+(\s+(?:-|—)\s+).*$").unwrap()
});

pub struct RepairOutcome {
    pub bytes: Vec<u8>,
    pub applied: Vec<Value>,
    pub skipped: Vec<Value>,
    pub diff: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Targets,
    Dependency,
    Acceptance,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Targets => "add_targets",
            Self::Dependency => "add_dependency",
            Self::Acceptance => "add_acceptance",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Targets => "entries",
            Self::Dependency => "on",
            Self::Acceptance => "items",
        }
    }
}

struct Repair<'a> {
    finding: &'a str,
    section: &'a str,
    kind: Kind,
    items: Vec<&'a Value>,
}

fn invalid(message: &'static str) -> EvidenceError {
    EvidenceError::refusal("invalid_repair", message)
}

fn other_line_break(character: char) -> bool {
    matches!(
        character,
        '\r' | '\u{85}' | '\u{2028}' | '\u{2029}' | '\u{b}' | '\u{c}' | '\u{1c}'..='\u{1e}'
    )
}

fn single_line(value: &Value) -> Result<&str, EvidenceError> {
    value
        .as_str()
        .filter(|value| !value.chars().any(|c| c == '\n' || other_line_break(c)))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid("repair entries must contain nonempty single-line text"))
}

fn select_repairs<'a>(
    result: &'a Value,
    accepted: &'a [Value],
    outcome: &mut RepairOutcome,
) -> Result<Vec<Repair<'a>>, EvidenceError> {
    let findings = result["findings"].as_array().map_or(&[][..], Vec::as_slice);
    let ids = accepted
        .iter()
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| invalid("accepted finding ids must be strings"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let unknown = ids
        .iter()
        .filter(|&&id| !findings.iter().any(|item| item["finding_id"] == id))
        .copied()
        .collect::<Vec<_>>();
    if !unknown.is_empty() {
        return Err(EvidenceError::with_details(
            "unknown_finding_id",
            format!(
                "accepted finding ids are absent from the round result: {}",
                unknown.join(", ")
            ),
            json!({"unknown_finding_ids": unknown}),
        ));
    }
    let mut resolved = Vec::new();
    let mut seen = HashSet::new();
    for id in ids.into_iter().filter(|id| seen.insert(*id)) {
        let finding = findings
            .iter()
            .rfind(|finding| finding["finding_id"] == id)
            .expect("accepted ids were checked");
        let Some(items) = finding["repairs"]
            .as_array()
            .filter(|items| !items.is_empty())
        else {
            outcome
                .skipped
                .push(json!({"finding_id": id, "reason": "prose_only"}));
            continue;
        };
        for item in items {
            let section = single_line(&item["section_id"])?;
            let kind = match item["kind"].as_str() {
                Some("add_targets") => Kind::Targets,
                Some("add_dependency") => Kind::Dependency,
                Some("add_acceptance") => Kind::Acceptance,
                _ => return Err(invalid("unrecognized typed review repair")),
            };
            let permitted = match finding["category"].as_str() {
                Some("gobby-format") => true,
                Some("traceability") => matches!(kind, Kind::Targets | Kind::Acceptance),
                Some("bad-sequencing") => kind == Kind::Dependency,
                Some("weak-testability") => kind == Kind::Acceptance,
                _ => false,
            };
            if !permitted || item.as_object().is_none_or(|fields| fields.len() != 3) {
                return Err(invalid(
                    "repair does not match its finding category and schema",
                ));
            }
            let items = item[kind.key()]
                .as_array()
                .filter(|items| !items.is_empty())
                .ok_or_else(|| invalid("repair payload must be a nonempty array"))?;
            resolved.push(Repair {
                finding: id,
                section,
                kind,
                items: items.iter().collect(),
            });
        }
    }
    Ok(resolved)
}

struct Edit {
    line: usize,
    delete: usize,
    insert: Vec<String>,
}

fn target_edit(
    lines: &[&str],
    mask: &[bool],
    start: usize,
    end: usize,
    bullets: Vec<String>,
) -> Edit {
    let header =
        (start + 1..end).rfind(|&index| !mask[index] && TARGET_HEADER.is_match(lines[index]));
    if let Some(header) = header {
        let tail = (header + 1..end)
            .find(|&index| {
                let text = lines[index].trim();
                !mask[index]
                    && (text.is_empty()
                        || TARGET_HEADER.is_match(text)
                        || text.starts_with('#')
                        || text.starts_with("`kind:")
                        || !(BULLET.is_match(text) || text.contains(['`', '/'])))
            })
            .unwrap_or(end);
        return Edit {
            line: tail,
            delete: 0,
            insert: bullets,
        };
    }
    let line = (start + 1..end)
        .find(|&index| !mask[index] && lines[index].trim().starts_with("`kind:"))
        .map_or(start + 1, |index| index + 1);
    let mut insert = vec![String::new(), "Targets:".to_owned()];
    insert.extend(bullets);
    if line == end || !lines[line].trim().is_empty() {
        insert.push(String::new());
    }
    Edit {
        line,
        delete: 0,
        insert,
    }
}

fn acceptance_body(item: &Value) -> Result<String, EvidenceError> {
    if item.as_object().is_none_or(|fields| fields.len() != 2) {
        return Err(invalid("acceptance repair requires prose and artifact"));
    }
    let prose = single_line(&item["prose"])?;
    let artifact = single_line(&item["artifact"])?;
    let valid = artifact.split_once(':').is_some_and(|(kind, value)| {
        matches!(kind, "file" | "symbol" | "test" | "behavior") && !value.trim().is_empty()
    });
    if !valid {
        return Err(invalid("acceptance repair has an invalid artifact"));
    }
    Ok(format!(
        "{}. {}.",
        prose.trim_end_matches('.'),
        artifact.trim_end_matches('.')
    ))
}

fn normalized(body: &str) -> String {
    body.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn section_edits(
    plan: &PlanStructure<'_>,
    mask: &[bool],
    section: &PlanSection<'_>,
    repairs: &[&Repair<'_>],
    outcome: &mut RepairOutcome,
) -> Result<Vec<Edit>, EvidenceError> {
    let lines = &plan.lines;
    let start = section.source_span.0 - 1;
    let end = section.source_span.1;
    let graph = Plan::new(&plan.sections);
    let mut dependencies = graph.dependency_refs(section);
    let existing_dependencies = dependencies.len();
    let mut targets: HashSet<_> = parse_symbol_targets(lines, std::slice::from_ref(section))
        .0
        .iter()
        .map(|target| target.reference())
        .collect();
    let items = &plan
        .details
        .sections
        .iter()
        .find(|item| item.section_id == section.section_id)
        .ok_or_else(|| invalid("repair target lacks acceptance details"))?
        .acceptance_items;
    let mut acceptance: HashSet<_> = items.iter().map(|item| normalized(&item.prose)).collect();
    let mut target_bullets = Vec::new();
    let mut acceptance_bodies = Vec::new();
    for repair in repairs {
        let mut added = Vec::new();
        for item in &repair.items {
            match repair.kind {
                Kind::Targets => {
                    let entry = single_line(item)?;
                    let (targets_found, issues) = parse_target_line(entry, section.section_id);
                    let [target] = targets_found.as_slice() else {
                        return Err(invalid("target repair entry must name exactly one target"));
                    };
                    if !issues.is_empty() {
                        return Err(invalid("target repair entry is invalid"));
                    }
                    let reference = target.reference();
                    if targets.insert(reference.clone()) {
                        let mut bullet = format!("- `{reference}`");
                        if target.wildcard {
                            let reason = target.scope_reason.as_deref().ok_or_else(|| {
                                invalid("wildcard target repair requires a scope reason")
                            })?;
                            bullet.push_str(" — scope-reason: ");
                            bullet.push_str(reason);
                        }
                        target_bullets.push(bullet);
                        added.push(reference);
                    }
                }
                Kind::Dependency => {
                    let reference = single_line(item)?;
                    let Some(target) = plan
                        .sections
                        .iter()
                        .find(|target| target.section_id == reference)
                    else {
                        return Err(invalid("dependency repair must name another plan section"));
                    };
                    if reference == section.section_id {
                        return Err(invalid("dependency repair must name another plan section"));
                    }
                    let phase = graph.phase(target).map(|phase| phase.section_id);
                    if !dependencies
                        .iter()
                        .any(|item| item == reference || Some(item.as_str()) == phase)
                    {
                        dependencies.push(reference.to_owned());
                        added.push(reference.to_owned());
                    }
                }
                Kind::Acceptance => {
                    let body = acceptance_body(item)?;
                    if acceptance.insert(normalized(&body)) {
                        acceptance_bodies.push(body.clone());
                        added.push(body);
                    }
                }
            }
        }
        if added.is_empty() {
            outcome
                .skipped
                .push(json!({"finding_id": repair.finding, "reason": "already_present"}));
        } else {
            outcome.applied.push(json!({"finding_id": repair.finding, "kind": repair.kind.name(), "section_id": repair.section, "added": added}));
        }
    }

    let marker =
        (start + 1..end).find(|&index| !mask[index] && lines[index].trim() == "**Acceptance:**");
    let mut edits = Vec::new();
    if !target_bullets.is_empty() {
        edits.push(target_edit(
            lines,
            mask,
            start,
            marker.unwrap_or(end),
            target_bullets,
        ));
    }
    if dependencies.len() != existing_dependencies {
        edits.push(Edit {
            line: start,
            delete: 1,
            insert: vec![format!(
                "{} (depends: {})",
                without_dependencies(lines[start]).trim_end(),
                dependencies.join(", ")
            )],
        });
    }
    if !acceptance_bodies.is_empty() {
        let marker = marker.ok_or_else(|| invalid("repair target has no acceptance block"))?;
        let last_number = items
            .iter()
            .filter_map(|item| item.item_id.rsplit_once('.'))
            .filter_map(|(_, last)| last.parse::<usize>().ok())
            .max()
            .unwrap_or(0);
        if last_number.checked_add(acceptance_bodies.len()).is_none() {
            return Err(invalid("repair acceptance item number is too large"));
        }
        let last = items.last().map_or(marker, |item| item.source_line - 1);
        let style = ACCEPTANCE_BULLET.captures(lines[last]);
        let indent = style
            .as_ref()
            .and_then(|matched| matched.get(1))
            .map_or("", |matched| matched.as_str());
        let separator = style
            .as_ref()
            .and_then(|matched| matched.get(2))
            .map_or(" - ", |matched| matched.as_str());
        let mut tail = last + 1;
        let mut crossed_blank = false;
        if !items.is_empty() {
            for index in last + 1..end {
                let line = lines[index];
                if !mask[index] {
                    if line.trim().is_empty() {
                        crossed_blank = true;
                        continue;
                    }
                    if crossed_blank && !line.starts_with(char::is_whitespace) {
                        break;
                    }
                }
                tail = index + 1;
            }
        }
        let insert = acceptance_bodies
            .into_iter()
            .enumerate()
            .map(|(index, body)| {
                format!(
                    "{indent}- {}.{}{separator}{body}",
                    section.section_id,
                    last_number + index + 1
                )
            })
            .collect();
        edits.push(Edit {
            line: tail,
            delete: 0,
            insert,
        });
    }
    Ok(edits)
}

pub fn apply_repairs(
    path: &Path,
    current: &[u8],
    result: &Value,
    accepted: &Value,
) -> Result<RepairOutcome, EvidenceError> {
    let mut outcome = RepairOutcome {
        bytes: current.to_vec(),
        applied: Vec::new(),
        skipped: Vec::new(),
        diff: String::new(),
    };
    let accepted = accepted
        .as_array()
        .ok_or_else(|| invalid("accepted finding ids must be an array"))?;
    let repairs = select_repairs(result, accepted, &mut outcome)?;
    if repairs.is_empty() {
        return Ok(outcome);
    }
    let text = std::str::from_utf8(current)
        .map_err(|_| EvidenceError::refusal("invalid_plan_encoding", "plan must be valid UTF-8"))?;
    if text.chars().any(other_line_break) {
        return Err(EvidenceError::refusal(
            "unsupported_plan_text",
            "plan must use bare LF line endings with no exotic line separators",
        ));
    }
    let parsed = validate_implementation_structure(path, current, None)
        .map_err(|_| invalid("plan does not parse before repairs"))?;
    let mut groups: Vec<(&str, Vec<&Repair<'_>>)> = Vec::new();
    for repair in &repairs {
        let section = parsed
            .sections
            .iter()
            .find(|section| section.section_id == repair.section)
            .ok_or_else(|| {
                EvidenceError::refusal(
                    "repair_section_missing",
                    "repair targets a section absent from the plan",
                )
            })?;
        if section.kind != PlanSectionKind::Deliverable {
            return Err(EvidenceError::refusal(
                "repair_section_not_deliverable",
                "repair target is not a deliverable",
            ));
        }
        if let Some((_, group)) = groups.iter_mut().find(|(id, _)| *id == repair.section) {
            group.push(repair);
        } else {
            groups.push((repair.section, vec![repair]));
        }
    }
    let (mask, _) = compute_fence_mask(&parsed.lines);
    let mut edits = Vec::new();
    for (id, group) in &groups {
        let section = parsed
            .sections
            .iter()
            .find(|section| section.section_id == *id)
            .expect("checked repair section");
        edits.extend(section_edits(&parsed, &mask, section, group, &mut outcome)?);
    }
    if edits.is_empty() {
        return Ok(outcome);
    }
    let mut lines = text
        .split_terminator('\n')
        .map(str::to_owned)
        .collect::<Vec<_>>();
    edits.sort_by_key(|edit| std::cmp::Reverse(edit.line));
    for edit in edits {
        lines.splice(edit.line..edit.line + edit.delete, edit.insert);
    }
    let mut updated = lines.join("\n");
    if text.ends_with('\n') {
        updated.push('\n');
    }
    let repaired = validate_implementation_structure(path, updated.as_bytes(), None)
        .map_err(|_| invalid("plan does not parse after repairs"))?;
    let old = build_section_manifest(current)?;
    let new = build_section_manifest(updated.as_bytes())?;
    if old.len() != new.len()
        || old.iter().zip(&new).any(|(left, right)| {
            left.section_id != right.section_id
                || (!groups.iter().any(|(id, _)| *id == left.section_id) && left != right)
        })
    {
        return Err(invalid("repairs changed unapproved plan sections"));
    }
    let (_, old_issues) = parse_symbol_targets(&parsed.lines, &parsed.sections);
    let (_, new_issues) = parse_symbol_targets(&repaired.lines, &repaired.sections);
    if new_issues.len() > old_issues.len() {
        return Err(invalid("repairs introduced target issues"));
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("invalid plan file name"))?;
    outcome.diff = TextDiff::from_lines(text, &updated)
        .unified_diff()
        .header(name, name)
        .missing_newline_hint(false)
        .to_string();
    outcome.bytes = updated.into_bytes();
    Ok(outcome)
}
