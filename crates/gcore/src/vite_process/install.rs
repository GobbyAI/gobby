//! Whether the web UI's dependencies must be installed, and why: `_npm_install_plan`
//! (`src/gobby/cli/utils_ui.py:202-253`).

use std::collections::HashMap;
use std::path::Path;

use crate::json::{COMPACT, Json, dumps};

type Members = [(String, Json)];

/// An `npm` run that the web UI needs.
#[derive(Debug)]
pub struct InstallPlan {
    /// Python's text, which names the first three differences.
    pub reason: String,
    /// `ci` or `install`.
    pub verb: &'static str,
}

/// The dependencies' install plan for the command line, or `None` when `node_modules` matches.
pub fn install_plan(web_dir: &Path) -> Option<InstallPlan> {
    let (reason, verb) = plan_with(web_dir, |differences| {
        let sample = &differences[..differences.len().min(3)];
        format!("{}: {}", differences.len(), sample.join("; "))
    })?;
    Some(InstallPlan { reason, verb })
}

/// Why the dependencies must be installed and the `npm` command that does it, or `None` when
/// `node_modules` matches. The reason goes to the log, so it names no package.
pub(super) fn plan(web_dir: &Path) -> Option<(String, &'static str)> {
    plan_with(web_dir, |differences| {
        format!("{} differences", differences.len())
    })
}

fn plan_with(
    web_dir: &Path,
    describe: impl Fn(&[String]) -> String,
) -> Option<(String, &'static str)> {
    let reason = mismatch(web_dir, describe)?;
    let verb = if web_dir.join("package-lock.json").is_file() {
        "ci"
    } else {
        "install"
    };
    Some((reason, verb))
}

/// `_lock_mismatch`.
fn mismatch(web_dir: &Path, describe: impl Fn(&[String]) -> String) -> Option<String> {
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
    Some(format!(
        "node_modules is out of sync with package-lock.json ({})",
        describe(&differences)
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
    let mut found = Vec::new();
    let mut unlocked = Vec::new();
    for (path, entry) in installed.iter().filter(|(path, _)| !path.is_empty()) {
        let Some(locked) = locked_by_path.get(path.as_str()) else {
            unlocked.push(format!("{path} installed but not locked"));
            continue;
        };
        let (version, wanted) = (member(entry, "version")?, member(locked, "version")?);
        if version != wanted {
            let (version, wanted) = (shown(version), shown(wanted));
            found.push(format!("{path} installed {version}, locked {wanted}"));
        }
    }
    found.append(&mut unlocked);
    for (path, entry) in locked.iter().filter(|(path, _)| !path.is_empty()) {
        if installed_by_path.contains_key(path.as_str()) {
            continue;
        }
        let mut optional = false;
        for flag in ["optional", "devOptional", "peerOptional"] {
            optional |= is_truthy(member(entry, flag)?);
        }
        if !optional {
            found.push(format!("{path} locked but not installed"));
        }
    }
    Some(found)
}

/// A version as Python prints it. npm writes only strings; any other JSON is shown as JSON.
fn shown(version: &Json) -> String {
    match version {
        Json::Null => "None".to_owned(),
        Json::Str(text) => text.clone(),
        other => dumps(other, COMPACT).unwrap_or_default(),
    }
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
