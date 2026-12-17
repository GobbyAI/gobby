//! Source ancestry admission for retained binary restores.

use std::process::Command;
use std::time::Duration;

use serde_json::{Map, Value};

use super::RestoreSource;
use crate::installed_set::{OUTPUT_LIMIT, capture_probe};

const CUT_TAG: &str = "refs/tags/port/CP-RUNNER-CUT";
const GIT_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(windows)]
const NULL_DEVICE: &str = "NUL";
#[cfg(not(windows))]
const NULL_DEVICE: &str = "/dev/null";

#[cfg(test)]
pub(super) mod tests;

pub(super) fn check_runner_cut(
    source: &RestoreSource<'_>,
    generation: &str,
    records: &Map<String, Value>,
    selected: &[&str],
) -> Result<(), String> {
    if !source.git.is_absolute() || !source.git.is_file() {
        return Err("restore requires an absolute trusted Git executable".to_owned());
    }
    if !source.checkout.is_absolute()
        || git(
            source,
            &["rev-parse", "--is-inside-work-tree", "--show-prefix"],
        )
        .as_deref()
            != Some("true")
    {
        return Err(format!(
            "trusted source checkout root is unavailable; generation {generation} is unproven"
        ));
    }
    let cut_ref = format!("{CUT_TAG}^{{commit}}");
    let cut = git(source, &["rev-parse", "--verify", "--quiet", &cut_ref])
        .filter(|commit| full_id(commit))
        .ok_or_else(|| {
            format!("source checkout has no usable {CUT_TAG}; generation {generation} is unproven")
        })?;
    let anchors = if records.contains_key("gdaemon") {
        &["gdaemon"][..]
    } else {
        selected
    };
    for &name in anchors {
        let commit = source_commit(records, name)
            .and_then(Value::as_str)
            .filter(|commit| full_id(commit))
            .ok_or_else(|| {
                format!("generation {generation} records no full source commit for {name}")
            })?;
        require_commit(source, generation, name, commit)?;
        if git(source, &["merge-base", "--is-ancestor", &cut, commit]).is_none() {
            return Err(format!(
                "{name} in generation {generation} was built from {commit}, which does not descend from {CUT_TAG} ({cut})"
            ));
        }
    }

    for &name in selected.iter().filter(|name| !anchors.contains(name)) {
        let Some(value) = source_commit(records, name).filter(|value| !value.is_null()) else {
            continue;
        };
        let commit = value
            .as_str()
            .filter(|commit| full_id(commit))
            .ok_or_else(|| {
                format!("generation {generation} records a malformed source commit for {name}")
            })?;
        require_commit(source, generation, name, commit)?;
    }
    Ok(())
}

fn source_commit<'a>(records: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    records.get(name)?.get("source_commit")
}

fn full_id(commit: &str) -> bool {
    // Python's retained format records the full, lowercase SHA-1 object ID.
    commit.len() == 40
        && commit
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn require_commit(
    source: &RestoreSource<'_>,
    generation: &str,
    name: &str,
    commit: &str,
) -> Result<(), String> {
    if git(source, &["cat-file", "-t", commit]).as_deref() == Some("commit") {
        Ok(())
    } else {
        Err(format!(
            "{name} in generation {generation} records source commit {commit}, which the checkout does not know as a commit"
        ))
    }
}

fn git(source: &RestoreSource<'_>, args: &[&str]) -> Option<String> {
    let mut command = Command::new(source.git);
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("GIT_"))
        {
            command.env_remove(key);
        }
    }
    command
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", NULL_DEVICE)
        .env("GIT_GRAFT_FILE", NULL_DEVICE)
        .arg("--no-replace-objects")
        .arg("-C")
        .arg(source.checkout)
        .args(args);
    let output = capture_probe(command, GIT_TIMEOUT).ok()?;
    if !output.status.success()
        || output.stdout.len() >= OUTPUT_LIMIT
        || output.stderr.len() >= OUTPUT_LIMIT
    {
        return None;
    }
    Some(std::str::from_utf8(&output.stdout).ok()?.trim().to_owned())
}
