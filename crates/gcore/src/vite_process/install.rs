//! Whether the web UI's dependencies must be installed, and why: `_npm_install_plan`
//! (`src/gobby/cli/utils_ui.py:202-253`).

use std::collections::HashMap;
use std::path::Path;

use crate::json::{Json, PYTHON, dumps};

/// How many differences a reason names (`src/gobby/cli/utils_ui.py:203`).
const SAMPLE: usize = 3;

type Members = [(String, Json)];

/// Why the dependencies must be installed and the `npm` command that does it, or `None` when
/// `node_modules` matches.
pub(super) fn plan(web_dir: &Path) -> Option<(String, &'static str)> {
    let reason = mismatch(web_dir)?;
    let verb = if web_dir.join("package-lock.json").is_file() {
        "ci"
    } else {
        "install"
    };
    Some((reason, verb))
}

/// `_lock_mismatch`.
fn mismatch(web_dir: &Path) -> Option<String> {
    let node_modules = web_dir.join("node_modules");
    if !node_modules.is_dir() {
        return Some("node_modules is missing".to_owned());
    }
    let lock_file = web_dir.join("package-lock.json");
    if !lock_file.is_file() {
        return None;
    }
    let compare = || {
        let locked = read_packages(&lock_file)?;
        let installed = read_packages(&node_modules.join(".package-lock.json"))?;
        differences(&locked, &installed)
    };
    let Some(differences) = compare() else {
        return Some(
            "could not read package-lock.json and node_modules/.package-lock.json to compare"
                .to_owned(),
        );
    };
    if differences.is_empty() {
        return None;
    }
    let count = differences.len();
    let sample = differences[..count.min(SAMPLE)].join("; ");
    Some(format!(
        "node_modules is out of sync with package-lock.json ({count}: {sample})"
    ))
}

fn read_packages(path: &Path) -> Option<Vec<(String, Json)>> {
    let Json::Object(members) = Json::parse(&std::fs::read_to_string(path).ok()?).ok()? else {
        return None;
    };
    let (_, packages) = members.into_iter().find(|(name, _)| name == "packages")?;
    match packages {
        Json::Object(packages) => Some(packages),
        _ => None,
    }
}

/// `_lock_differences`: the paths where the installed tree disagrees with the lock file, or
/// `None` when an entry that must be read is not an object. The root entry, which has an
/// empty path, does not count, nor does an optional package that is not installed.
fn differences(locked: &Members, installed: &Members) -> Option<Vec<String>> {
    let locked_by_path: HashMap<&str, &Json> = by_path(locked);
    let installed_by_path: HashMap<&str, &Json> = by_path(installed);
    let mut versions = Vec::new();
    let mut not_locked = Vec::new();
    for (path, entry) in installed.iter().filter(|(path, _)| !path.is_empty()) {
        let Some(locked) = locked_by_path.get(path.as_str()) else {
            not_locked.push(format!("{path} installed but not locked"));
            continue;
        };
        let (found, wanted) = (member(entry, "version")?, member(locked, "version")?);
        if found != wanted {
            versions.push(format!(
                "{path} installed {}, locked {}",
                shown(found),
                shown(wanted)
            ));
        }
    }
    let mut not_installed = Vec::new();
    for (path, entry) in locked.iter().filter(|(path, _)| !path.is_empty()) {
        if installed_by_path.contains_key(path.as_str()) {
            continue;
        }
        let mut optional = false;
        for flag in ["optional", "devOptional", "peerOptional"] {
            optional |= is_truthy(member(entry, flag)?);
        }
        if !optional {
            not_installed.push(format!("{path} locked but not installed"));
        }
    }
    Some([versions, not_locked, not_installed].concat())
}

fn by_path(packages: &Members) -> HashMap<&str, &Json> {
    packages
        .iter()
        .map(|(path, entry)| (path.as_str(), entry))
        .collect()
}

/// `entry.get(name)`, which is null for a missing member. `None` when `entry` is no object.
fn member<'a>(entry: &'a Json, name: &str) -> Option<&'a Json> {
    let Json::Object(members) = entry else {
        return None;
    };
    let found = members.iter().find(|(member, _)| member == name);
    Some(found.map_or(&Json::Null, |(_, value)| value))
}

/// A version as Python's `f"{version}"` shows it. npm writes text or leaves it out.
fn shown(version: &Json) -> String {
    match version {
        Json::Null => "None".to_owned(),
        Json::Str(text) => text.clone(),
        other => dumps(other, PYTHON).unwrap_or_default(),
    }
}

/// `bool(value)`.
fn is_truthy(value: &Json) -> bool {
    match value {
        Json::Null => false,
        Json::Bool(flag) => *flag,
        Json::Int(digits) => digits != "0",
        Json::Float(number) => *number != 0.0,
        Json::Str(text) => !text.is_empty(),
        Json::Array(items) => !items.is_empty(),
        Json::Object(members) => !members.is_empty(),
    }
}
