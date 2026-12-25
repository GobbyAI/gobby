//! The path rules of a landing (`src/gobby/tasks/landing_policy.py:18-91`) and the generated
//! files a dirty main checkout may hold (`src/gobby/agents/isolation_git_hygiene.py:16-154`).

use std::collections::BTreeSet;
use std::path::Path;

use gobby_core::admission::py_strip;
use serde_json::{Map, Value};

use crate::targets::realpath;

const IDENTITY_PIN: &str = "src/gobby/storage/schema_expected_identity.json";
const PROJECT_JSON: &str = ".gobby/project.json";

/// What activates a landed path, weakest first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Activation {
    None,
    Reload,
    UiBuild,
    Restart,
    Cutover,
}

fn activation(path: &str) -> Activation {
    if path.starts_with("crates/") || ["Cargo.toml", "Cargo.lock", IDENTITY_PIN].contains(&path) {
        return Activation::Cutover;
    }
    let file_in = |directory: &str| {
        path.strip_prefix(directory)
            .filter(|file| !file.contains('/'))
    };
    // Startup imports workflow files from registered projects' main checkouts.
    if [
        ".gobby/workflows/pipelines/",
        ".gobby/workflows/rules/",
        ".gobby/workflows/agents/",
        ".gobby/workflows/variables/",
    ]
    .into_iter()
    .filter_map(file_in)
    .any(|file| file.ends_with(".yaml") || file.ends_with(".yml"))
    {
        return Activation::Restart;
    }
    // A cache reload syncs these to the rows each new spawn reads.
    if file_in("src/gobby/install/shared/workflows/agents/")
        .is_some_and(|file| file.ends_with(".yaml"))
    {
        return Activation::Reload;
    }
    if path.starts_with("src/gobby/") || ["pyproject.toml", "uv.lock"].contains(&path) {
        Activation::Restart
    } else if path.starts_with("web/") {
        Activation::UiBuild
    } else {
        Activation::None
    }
}

/// The strongest activation class among `paths`.
pub(super) fn classify(paths: &BTreeSet<String>) -> &'static str {
    let classes: BTreeSet<Activation> = paths.iter().map(|path| activation(path)).collect();
    let strongest = classes.last().copied().unwrap_or(Activation::None);
    // Startup reloads agents; the UI still needs its own build.
    let both = [Activation::Reload, Activation::UiBuild]
        .iter()
        .all(|class| classes.contains(class));
    match if both {
        strongest.max(Activation::Restart)
    } else {
        strongest
    } {
        Activation::None => "none",
        Activation::Reload => "reload",
        Activation::UiBuild => "ui_build",
        Activation::Restart => "restart",
        Activation::Cutover => "cutover",
    }
}

/// Schema assets must land with their Python identity carrier.
pub(super) fn missing_schema_carriers(paths: &BTreeSet<String>) -> Vec<&'static str> {
    let schema = paths.iter().any(|path| {
        path.starts_with("crates/gcore/assets/schema/migrations/")
            || path == "crates/gcore/assets/schema/baseline.sql"
            || path == "crates/gcore/src/schema/assets.rs"
    });
    if schema && !paths.contains(IDENTITY_PIN) {
        vec![IDENTITY_PIN]
    } else {
        Vec::new()
    }
}

/// Whether porcelain `status` of `checkout` names anything but generated isolation files of
/// `repo`.
pub(super) fn blocks(status: &str, checkout: &Path, repo: &Path) -> bool {
    status.lines().any(|line| {
        let path = porcelain_path(line);
        let generated = [
            ".mcp.json",
            ".claude/",
            ".codex/",
            ".factory/hooks/hooks.json",
            ".gobby/isolation.json",
        ]
        .contains(&path)
            || (line.starts_with("?? ")
                && [".claude/", ".codex/", ".factory/"]
                    .iter()
                    .any(|directory| path.starts_with(directory)))
            || (path == PROJECT_JSON && generated_project(checkout, repo));
        !generated
    })
}

fn porcelain_path(line: &str) -> &str {
    let path = py_strip(
        line.get(3..)
            .filter(|path| !path.is_empty())
            .unwrap_or(line),
    );
    path.rsplit_once(" -> ")
        .map_or(path, |(_, renamed)| renamed)
        .trim_matches('"')
}

/// Whether the project metadata in `checkout` was generated for an isolation of `repo`.
fn generated_project(checkout: &Path, repo: &Path) -> bool {
    let load = |root: &Path| -> Option<Map<String, Value>> {
        serde_json::from_str(&std::fs::read_to_string(root.join(PROJECT_JSON)).ok()?).ok()
    };
    fn field<'a>(project: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
        project
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    }
    let Some(project) = load(checkout) else {
        return false;
    };
    let (Some(parent), Some(parent_id), Some(id)) = (
        field(&project, "parent_project_path"),
        field(&project, "parent_project_id"),
        field(&project, "id"),
    ) else {
        return false;
    };
    let source = load(repo);
    let source_id = source.as_ref().and_then(|source| field(source, "id"));
    realpath(parent) == realpath(&repo.to_string_lossy())
        && id == parent_id
        && source_id.is_none_or(|source| source == id)
}
