//! Match acceptance artifacts in leaf validation criteria.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use crate::document::{PlanAcceptanceItem, PlanArtifactKind};

static PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:[A-Za-z0-9_.-]+/)+[A-Za-z0-9_.:-]+").expect("artifact path grammar")
});
static BARE_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[A-Za-z0-9_.-]+\.(?:md|py|ya?ml|toml|json)").expect("bare file grammar")
});
static TEST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"((?:[A-Za-z0-9_.-]+/)+[A-Za-z0-9_.-]+\.py)::([A-Za-z_][A-Za-z0-9_]*)")
        .expect("test reference grammar")
});
static NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*").expect("test name grammar"));
static TASK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"#\d+").expect("task reference grammar"));

pub(super) fn artifact_referenced(item: &PlanAcceptanceItem<'_>, criteria: &str) -> bool {
    let reference = item.artifact_ref.as_str();
    match item.artifact_kind {
        PlanArtifactKind::Symbol => {
            contains(criteria, reference, false)
                || reference
                    .rsplit_once('.')
                    .is_some_and(|(_, name)| contains(criteria, name, false))
        }
        PlanArtifactKind::Test => {
            if contains(criteria, reference, false) {
                return true;
            }
            let reference = clean(reference);
            let mut candidates: Vec<_> = TEST
                .captures_iter(reference)
                .filter_map(|parts| Some((parts.get(1)?.as_str(), parts.get(2)?.as_str())))
                .collect();
            if candidates.is_empty()
                && let Some((path, test)) = reference.split_once("::")
                && let Some(name) = NAME.find(test)
            {
                candidates.push((path, name.as_str()));
            }
            candidates.into_iter().any(|(path, name)| {
                contains(criteria, name, false)
                    && (contains(criteria, path, true) || path_parts(criteria, path))
            })
        }
        PlanArtifactKind::File => {
            let mut candidates = path_candidates(reference);
            add_extracted_paths(reference, &mut candidates);
            let markers: Vec<_> = ["file:", "symbol:", "test:", "behavior:"]
                .into_iter()
                .filter(|marker| reference.contains(marker))
                .collect();
            paths_referenced(criteria, &candidates)
                || (!markers.is_empty() && markers.iter().all(|marker| criteria.contains(marker)))
        }
        PlanArtifactKind::Behavior => {
            let folded = criteria.to_lowercase();
            if contains(&folded, &reference.to_lowercase(), false)
                || contains(&folded, &reference.replace('`', "").to_lowercase(), false)
            {
                return true;
            }
            let mut candidates = BTreeSet::new();
            for source in [&item.prose, &item.artifact_ref] {
                add_extracted_paths(source, &mut candidates);
                candidates.extend(
                    BARE_FILE
                        .find_iter(source)
                        .filter(|found| {
                            !source[..found.start()]
                                .ends_with(|c| identifier(c) || matches!(c, '.' | '/' | '-'))
                        })
                        .map(|found| found.as_str().to_owned()),
                );
            }
            paths_referenced(criteria, &candidates)
                || TASK
                    .find_iter(reference)
                    .any(|task| contains(criteria, task.as_str(), false))
        }
    }
}

fn clean(reference: &str) -> &str {
    let trimmed = reference.trim().trim_end_matches(['.', ';', ',']);
    for quote in ['`', '"', '\''] {
        if let Some(value) = trimmed
            .strip_prefix(quote)
            .and_then(|value| value.strip_suffix(quote))
        {
            return value.trim();
        }
    }
    trimmed.trim()
}

fn identifier(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '_'
}

fn path_tail(text: &str) -> bool {
    let mut characters = text.chars();
    match characters.next() {
        Some('/') => true,
        Some('.') => characters.next().is_some_and(|c| identifier(c) || c == '-'),
        Some(c) => identifier(c) || c == '-',
        None => false,
    }
}

fn match_at(haystack: &str, needle: &str, path: bool, offset: usize) -> Option<usize> {
    let needle = clean(needle);
    if needle.is_empty() {
        return None;
    }
    haystack[offset..]
        .match_indices(needle)
        .find_map(|(index, value)| {
            let index = index + offset;
            let before =
                haystack[..index].ends_with(|c| identifier(c) || (path && matches!(c, '.' | '-')));
            let end = index + value.len();
            let after = if path {
                path_tail(&haystack[end..])
            } else {
                haystack[end..].starts_with(identifier)
            };
            (!before && !after).then_some(end)
        })
}

fn contains(haystack: &str, needle: &str, path: bool) -> bool {
    match_at(haystack, needle, path, 0).is_some()
}

fn path_candidates(reference: &str) -> BTreeSet<String> {
    let cleaned = clean(reference).trim_end_matches(['.', ',', ';', ')']);
    let mut result = BTreeSet::new();
    if cleaned.is_empty() {
        return result;
    }
    result.insert(cleaned.to_owned());
    if let Some(relative) = cleaned.strip_prefix("./") {
        result.insert(relative.to_owned());
    }
    let parts: Vec<_> = Path::new(cleaned)
        .components()
        .filter_map(|part| part.as_os_str().to_str())
        .collect();
    if parts.len() >= 2 {
        result.insert(parts[parts.len() - 2..].join("/"));
    }
    if cleaned.starts_with('/')
        && let Some(anchor) = ["src", "tests", "docs", "web", "schemas", ".gobby"]
            .iter()
            .find_map(|anchor| parts.iter().position(|part| part == anchor))
    {
        result.insert(parts[anchor..].join("/"));
    }
    result
}

fn add_extracted_paths(source: &str, candidates: &mut BTreeSet<String>) {
    candidates.extend(
        PATH.find_iter(source)
            .flat_map(|found| path_candidates(found.as_str())),
    );
}

fn path_parts(criteria: &str, path: &str) -> bool {
    let parts: Vec<_> = Path::new(clean(path))
        .components()
        .filter_map(|part| part.as_os_str().to_str())
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.len() < 2 {
        return false;
    }
    let normalized = criteria
        .to_lowercase()
        .replace(['`', '\'', '/', '\\', '"'], " ");
    let last_two = &parts[parts.len() - 2..];
    match_at(&normalized, &last_two[0].to_lowercase(), true, 0).is_some_and(|position| {
        match_at(&normalized, &last_two[1].to_lowercase(), true, position).is_some()
    })
}

fn paths_referenced(criteria: &str, candidates: &BTreeSet<String>) -> bool {
    candidates
        .iter()
        .any(|path| contains(criteria, path, true) || path_parts(criteria, path))
}
