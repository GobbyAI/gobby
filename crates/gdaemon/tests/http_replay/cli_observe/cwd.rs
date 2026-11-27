//! The cwd fixtures of a sealed CLI run, read from `tests/contracts/cli_cwd_fixtures.json`, the
//! file the Python recorder reads (`tests/contracts/recorder_v3_cli_fixtures.py`).
//!
//! A cli case's `invocation.cwd` names `scratch` (the sealed run's empty cwd, the default),
//! `project` (the family daemon's project directory, which a replay target does not have) or
//! `git` (a fresh one-commit repository under the sealed home, at the file's pinned `head`), or
//! `archive` (a fresh directory under the sealed home holding the synthetic pack archive of the
//! variant the invocation's `archive` key names, whose bytes have that variant's pinned `sha256`;
//! the Python module's docstring gives its byte layout).
//!
//! An `archive` cwd is refused before it is built when the invocation's `archive` key is not a
//! string the fixture file lists as a variant, or when the sealed home holds a daemon pid file
//! (`gobby.pid`): `gobby unpack` stops the daemon that file names and starts a detached daemon
//! process when it finishes.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use super::super::cli_send_policy::ARCHIVE_KEY;
pub(super) use super::super::cli_send_policy::CWD_FIXTURES_PATH;
use super::super::corpus::Case;

/// The fixture a case runs in when its invocation names none.
const DEFAULT_CWD: &str = "scratch";

/// One fixture's spec, `key`, from the shared cwd fixture file.
fn fixture_spec(key: &str) -> Result<Value, String> {
    let text = std::fs::read_to_string(CWD_FIXTURES_PATH)
        .map_err(|error| format!("cannot read the cwd fixture file: {error}"))?;
    let document: Value = serde_json::from_str(&text)
        .map_err(|error| format!("the cwd fixture file is not JSON: {error}"))?;
    Ok(document[key].clone())
}

fn git_spec() -> Result<Value, String> {
    fixture_spec("git")
}

/// Build `case_name`'s `archive` fixture of `variant` afresh under `home`, and return its
/// directory.
///
/// Red stub: it makes the directory and writes no archive yet, and neither it nor
/// [`case_cwd`] refuses an unlisted variant or a home holding a daemon pid file.
pub(super) fn archive_fixture(
    home: &Path,
    case_name: &str,
    variant: &str,
) -> Result<PathBuf, String> {
    let spec = fixture_spec("archive")?;
    let dir = spec["dir"]
        .as_str()
        .ok_or_else(|| "the archive fixture gives no dir".to_owned())?;
    let dir = home.join(dir).join(case_name);
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("the {variant} archive fixture {}: {error}", dir.display()))?;
    Ok(dir)
}

fn spec_text<'a>(spec: &'a Value, key: &str) -> Result<&'a str, String> {
    spec[key]
        .as_str()
        .ok_or_else(|| format!("the git fixture gives no {key}"))
}

/// Run one git step of the fixture build in `dir`, with no system or global config and the
/// spec's fixed identity; its trimmed stdout.
fn git(dir: &Path, spec: &Value, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    if let Some(parent) = dir.parent() {
        command.env("GIT_CEILING_DIRECTORIES", parent);
    }
    for role in ["AUTHOR", "COMMITTER"] {
        for (part, key) in [("NAME", "name"), ("EMAIL", "email"), ("DATE", "date")] {
            command.env(format!("GIT_{role}_{part}"), spec_text(spec, key)?);
        }
    }
    let step = args.first().copied().unwrap_or_default();
    let done = command
        .output()
        .map_err(|error| format!("the git fixture step git {step} cannot start: {error}"))?;
    if !done.status.success() {
        return Err(format!(
            "the git fixture step git {step} failed: {}",
            String::from_utf8_lossy(&done.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&done.stdout).trim().to_owned())
}

/// A git fixture lives at `<home>/<dir>/<case name>`, so a case name is one plain directory name.
fn is_directory_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// Build `case_name`'s `git` fixture afresh under `home`, and return its directory.
pub(super) fn git_fixture(home: &Path, case_name: &str) -> Result<PathBuf, String> {
    if !is_directory_name(case_name) {
        return Err(format!(
            "cli case {case_name:?} is not a git fixture directory name"
        ));
    }
    let spec = git_spec()?;
    let dir = home.join(spec_text(&spec, "dir")?).join(case_name);
    let io = |error: std::io::Error| format!("the git fixture {}: {error}", dir.display());
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(io)?;
    }
    std::fs::create_dir_all(&dir).map_err(io)?;
    let files = spec["files"]
        .as_object()
        .ok_or_else(|| "the git fixture gives no files".to_owned())?;
    let mut names: Vec<&str> = Vec::with_capacity(files.len());
    for (relative, text) in files {
        let text = text
            .as_str()
            .ok_or_else(|| format!("the git fixture file {relative} is not text"))?;
        let target = dir.join(relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(io)?;
        }
        std::fs::write(&target, text).map_err(io)?;
        names.push(relative);
    }
    names.sort_unstable();
    let branch = spec_text(&spec, "branch")?;
    git(&dir, &spec, &["init", "-q", "--template=", "-b", branch])?;
    let mut add = vec!["add", "--"];
    add.extend(names);
    git(&dir, &spec, &add)?;
    git(
        &dir,
        &spec,
        &["commit", "-q", "-m", spec_text(&spec, "message")?],
    )?;
    let head = git(&dir, &spec, &["rev-parse", "HEAD"])?;
    let pinned = spec_text(&spec, "head")?;
    if head != pinned {
        return Err(format!(
            "the git fixture built {head}, not the pinned head {pinned}"
        ));
    }
    Ok(dir)
}

/// The cwd `case` runs in under a sealed run whose home is `home` and whose empty cwd is
/// `scratch`: its `invocation.cwd` fixture, opened fresh for this run.
pub(super) fn case_cwd(case: &Case, home: &Path, scratch: &Path) -> Result<PathBuf, String> {
    let fixture = case
        .invocation
        .as_ref()
        .and_then(|invocation| invocation.get("cwd"))
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_CWD);
    match fixture {
        DEFAULT_CWD => Ok(scratch.to_path_buf()),
        "project" => Err(format!(
            "cli case {:?} names the project cwd fixture, but this replay has no family project",
            case.name
        )),
        "git" => git_fixture(home, &case.name),
        "archive" => {
            if !is_directory_name(&case.name) {
                return Err(format!(
                    "cli case {:?} is not an archive fixture directory name",
                    case.name
                ));
            }
            let named = case
                .invocation
                .as_ref()
                .and_then(|invocation| invocation.get(ARCHIVE_KEY))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let variant = match named {
                Some(variant) => variant,
                None => fixture_spec("archive")?["default_variant"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "the archive fixture names no default variant".to_owned())?,
            };
            archive_fixture(home, &case.name, &variant)
        }
        other => Err(format!(
            "cli case {:?} names the cwd {other:?}, which is not a cwd fixture",
            case.name
        )),
    }
}
