//! The cwd fixtures of a sealed CLI run, read from `tests/contracts/cli_cwd_fixtures.json`, the
//! file the Python recorder reads (`tests/contracts/recorder_v3_cli_fixtures.py`).
//!
//! A cli case's `invocation.cwd` names `scratch` (the sealed run's empty cwd, the default),
//! `project` (the family daemon's project directory, which a replay target does not have) or
//! `git` (a fresh one-commit repository under the sealed home, at the file's pinned `head`), or
//! `archive` (a fresh directory under the sealed home holding the synthetic pack archive of the
//! variant the invocation's `archive` key names, whose bytes have that variant's pinned `sha256`;
//! the Python module's docstring gives its byte layout), or `plan` (a fresh directory under the
//! sealed home holding the fixture's `files`, a `.gobby/project.json` naming a fixed synthetic
//! project, and the plan file of the variant the invocation's `plan` key names).
//!
//! An `archive` cwd is refused before it is built when the invocation's `archive` key is not a
//! string the fixture file lists as a variant, or when the sealed home holds a daemon pid file
//! (`gobby.pid`): `gobby unpack` stops the daemon that file names and starts a detached daemon
//! process when it finishes. A `plan` cwd is refused before it is built when the invocation's
//! `plan` key is not a string the fixture file lists as a variant.

#[cfg(unix)]
use std::ffi::CString;
use std::io;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;
use sha2::{Digest, Sha256};

pub(super) use super::super::cli_send_policy::CWD_FIXTURES_PATH;
use super::super::cli_send_policy::{
    AGED_BUILD_CACHE_KEY, ARCHIVE_KEY, PLAN_KEY, TRANSCRIPT_ARCHIVE_KEY, archive_variant_names,
    plan_variant_names,
};
use super::super::corpus::Case;
use super::archive::archive_bytes;

/// The fixture a case runs in when its invocation names none.
const DEFAULT_CWD: &str = "scratch";
/// The cwd fixture seeded from the case's project and file steps.
const CHECKOUT_CWD: &str = "checkout";
/// The cwd fixture that holds a synthetic pack archive.
const ARCHIVE_CWD: &str = "archive";
/// The cwd fixture that holds a synthetic plan file in its own project directory.
const PLAN_CWD: &str = "plan";
/// The file under the sealed home that names a live daemon.
const DAEMON_PID_FILE: &str = "gobby.pid";

/// One fixture's spec, `key`, from the shared cwd fixture file.
fn fixture_spec(key: &str) -> Result<Value, String> {
    let text = std::fs::read_to_string(CWD_FIXTURES_PATH)
        .map_err(|error| format!("cannot read the cwd fixture file: {error}"))?;
    let document: Value = serde_json::from_str(&text)
        .map_err(|error| format!("the cwd fixture file is not JSON: {error}"))?;
    Ok(document[key].clone())
}

/// Stage the selected deterministic gzip member under the sealed CLI home.
pub(super) fn stage_transcript_archive(home: &Path, invocation: &Value) -> Result<(), String> {
    let Some(variant) = invocation.get(TRANSCRIPT_ARCHIVE_KEY) else {
        return Ok(());
    };
    let spec = fixture_spec(TRANSCRIPT_ARCHIVE_KEY)?;
    let external_id = variant
        .as_str()
        .filter(|name| is_directory_name(name))
        .ok_or_else(|| format!("invalid {TRANSCRIPT_ARCHIVE_KEY} variant {variant}"))?;
    let variant = spec["variants"]
        .get(external_id)
        .ok_or_else(|| format!("invalid {TRANSCRIPT_ARCHIVE_KEY} variant {external_id:?}"))?;
    let data = STANDARD
        .decode(spec_text(variant, "gzip_base64")?)
        .map_err(|error| format!("the transcript archive fixture is not base64: {error}"))?;
    let directory = spec_text(&spec, "dir")?;
    if !is_directory_name(directory) {
        return Err("the transcript archive must stay in the sealed CLI home".to_owned());
    }
    let directory = home.join(directory);
    let archive = directory.join(format!("{external_id}.jsonl.gz"));
    if directory.is_symlink() || archive.is_symlink() {
        return Err("the transcript archive must stay in the sealed CLI home".to_owned());
    }
    std::fs::create_dir_all(&directory)
        .and_then(|()| std::fs::write(archive, data))
        .map_err(|error| format!("cannot stage the transcript archive: {error}"))
}

/// Stage an unowned build folder and set the same fixed age on its file and directory.
pub(super) fn stage_aged_build_cache(home: &Path, invocation: &Value) -> Result<(), String> {
    use std::fs::FileTimes;
    use std::path::Component;
    use std::time::{Duration, UNIX_EPOCH};

    let Some(variant) = invocation.get(AGED_BUILD_CACHE_KEY) else {
        return Ok(());
    };
    let spec = fixture_spec(AGED_BUILD_CACHE_KEY)?;
    let name = variant
        .as_str()
        .filter(|name| is_directory_name(name))
        .ok_or_else(|| format!("invalid {AGED_BUILD_CACHE_KEY} variant {variant}"))?;
    let variant = spec["variants"]
        .get(name)
        .ok_or_else(|| format!("invalid {AGED_BUILD_CACHE_KEY} variant {name:?}"))?;
    let root = Path::new(spec_text(&spec, "dir")?);
    let file = spec_text(variant, "file")?;
    let text = spec_text(variant, "text")?;
    if root.as_os_str().is_empty()
        || !root
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        || !is_directory_name(file)
    {
        return Err("the build cache fixture must stay in the sealed CLI home".to_owned());
    }
    let mtime = spec["mtime"]
        .as_u64()
        .and_then(|seconds| UNIX_EPOCH.checked_add(Duration::from_secs(seconds)))
        .ok_or_else(|| "the build cache fixture needs a valid epoch time".to_owned())?;
    let folder = home.join(root).join(name);
    let built = folder.join(file);
    let times = FileTimes::new().set_accessed(mtime).set_modified(mtime);
    std::fs::create_dir_all(&folder)
        .and_then(|()| std::fs::write(&built, text))
        .and_then(|()| set_fixture_times(&built, times))
        .and_then(|()| set_fixture_times(&folder, times))
        .map_err(|error| format!("cannot stage the build cache fixture: {error}"))
}

#[cfg(not(windows))]
fn set_fixture_times(path: &Path, times: std::fs::FileTimes) -> io::Result<()> {
    std::fs::File::open(path)?.set_times(times)
}

#[cfg(windows)]
fn set_fixture_times(path: &Path, times: std::fs::FileTimes) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_WRITE_ATTRIBUTES,
    };

    // The same handle operation applies to the file and its fixture directory.
    std::fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?
        .set_times(times)
}

fn git_spec() -> Result<Value, String> {
    fixture_spec("git")
}

/// Build `case_name`'s `archive` fixture of `variant` afresh under `home`, and return its
/// directory.
///
/// Refused before anything is written when the fixture lists no such variant, when the home
/// holds a daemon pid file (unpack would stop that daemon and then start a detached one), or when
/// the built bytes drift from the variant's pinned sha256.
pub(super) fn archive_fixture(
    home: &Path,
    case_name: &str,
    variant: &str,
) -> Result<PathBuf, String> {
    let spec = fixture_spec(ARCHIVE_CWD)?;
    let variants = archive_variant_names()?;
    if !variants.iter().any(|name| name == variant) {
        return Err(format!(
            "cli case {case_name:?} names the archive variant {variant:?}, which the archive \
             fixture does not list ({variants:?})"
        ));
    }
    if home.join(DAEMON_PID_FILE).exists() {
        return Err(format!(
            "cli case {case_name:?} names the archive cwd, but the sealed home holds the daemon \
             pid file {DAEMON_PID_FILE}, whose daemon unpack would stop and then restart"
        ));
    }
    let blob = archive_bytes(&spec, variant)?;
    let digest = format!("{:x}", Sha256::digest(&blob));
    let pinned = spec["variants"][variant]["sha256"]
        .as_str()
        .ok_or_else(|| format!("the archive variant {variant:?} pins no sha256"))?;
    if digest != pinned {
        return Err(format!(
            "the {variant} archive fixture built {digest}, not the pinned sha256 {pinned}"
        ));
    }
    let dir = spec["dir"]
        .as_str()
        .ok_or_else(|| "the archive fixture gives no dir".to_owned())?;
    let file = archive_file(&spec)?;
    let dir = home.join(dir).join(case_name);
    let io = |error: std::io::Error| format!("the archive fixture {}: {error}", dir.display());
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(io)?;
    }
    std::fs::create_dir_all(&dir).map_err(io)?;
    std::fs::write(dir.join(file), blob).map_err(io)?;
    Ok(dir)
}

/// Build `case_name`'s `plan` fixture of `variant` afresh under `home`, and return its directory.
///
/// The directory holds the fixture's `files` (each a relative path under it) and the variant's
/// plan file. Refused before anything is written when the fixture lists no such variant or a
/// file path leaves the directory.
pub(super) fn plan_fixture(home: &Path, case_name: &str, variant: &str) -> Result<PathBuf, String> {
    let variants = plan_variant_names()?;
    if !variants.iter().any(|name| name == variant) {
        return Err(format!(
            "cli case {case_name:?} names the plan variant {variant:?}, which the plan fixture \
             does not list ({variants:?})"
        ));
    }
    let spec = fixture_spec(PLAN_CWD)?;
    let dir = spec["dir"]
        .as_str()
        .ok_or_else(|| "the plan fixture gives no dir".to_owned())?;
    let file = spec["file"]
        .as_str()
        .ok_or_else(|| "the plan fixture gives no file".to_owned())?;
    let text = spec["variants"][variant]["text"]
        .as_str()
        .ok_or_else(|| format!("the plan variant {variant:?} gives no text"))?;
    let mut files: Vec<(&str, &str)> = vec![(file, text)];
    for (relative, text) in spec["files"]
        .as_object()
        .ok_or_else(|| "the plan fixture gives no files".to_owned())?
    {
        let text = text
            .as_str()
            .ok_or_else(|| format!("the plan fixture file {relative} is not text"))?;
        files.push((relative, text));
    }
    for (relative, _) in &files {
        let path = Path::new(relative);
        let inside = path.components().next().is_some()
            && path
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)));
        if !inside {
            return Err(format!(
                "the plan fixture file {relative:?} leaves its directory"
            ));
        }
    }
    let dir = home.join(dir).join(case_name);
    let io = |error: std::io::Error| format!("the plan fixture {}: {error}", dir.display());
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(io)?;
    }
    std::fs::create_dir_all(&dir).map_err(io)?;
    for (relative, text) in files {
        let target = dir.join(relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(io)?;
        }
        std::fs::write(&target, text).map_err(io)?;
    }
    Ok(dir)
}

fn archive_file(spec: &Value) -> Result<&str, String> {
    spec["file"]
        .as_str()
        .ok_or_else(|| "the archive fixture gives no file".to_owned())
}

/// The archive beside `cwd` when `case` runs in the `archive` cwd, else `None`.
pub(super) fn archive_path(case: &Case, cwd: &Path) -> Result<Option<PathBuf>, String> {
    if fixture_name(case) != ARCHIVE_CWD {
        return Ok(None);
    }
    let spec = fixture_spec(ARCHIVE_CWD)?;
    Ok(Some(cwd.join(archive_file(&spec)?)))
}

/// The cwd fixture `case`'s invocation names, else the default.
fn fixture_name(case: &Case) -> &str {
    case.invocation
        .as_ref()
        .and_then(|invocation| invocation.get("cwd"))
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_CWD)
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
    match fixture_name(case) {
        DEFAULT_CWD => Ok(scratch.to_path_buf()),
        "project" => Err(format!(
            "cli case {:?} names the project cwd fixture, but this replay has no family project",
            case.name
        )),
        CHECKOUT_CWD => checkout_fixture(case, scratch)
            .map_err(|error| format!("cli case {:?}: {error}", case.name)),
        "git" => git_fixture(home, &case.name),
        ARCHIVE_CWD => {
            if !is_directory_name(&case.name) {
                return Err(format!(
                    "cli case {:?} is not an archive fixture directory name",
                    case.name
                ));
            }
            let named = case
                .invocation
                .as_ref()
                .and_then(|invocation| invocation.get(ARCHIVE_KEY));
            let variant = match named {
                None => fixture_spec(ARCHIVE_CWD)?["default_variant"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "the archive fixture names no default variant".to_owned())?,
                Some(Value::String(variant)) => variant.clone(),
                Some(other) => {
                    return Err(format!(
                        "cli case {:?} names the archive variant {other}, which is not a \
                         variant name",
                        case.name
                    ));
                }
            };
            archive_fixture(home, &case.name, &variant)
        }
        PLAN_CWD => {
            if !is_directory_name(&case.name) {
                return Err(format!(
                    "cli case {:?} is not a plan fixture directory name",
                    case.name
                ));
            }
            let named = case
                .invocation
                .as_ref()
                .and_then(|invocation| invocation.get(PLAN_KEY));
            let variant = match named {
                None => fixture_spec(PLAN_CWD)?["default_variant"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "the plan fixture names no default variant".to_owned())?,
                Some(Value::String(variant)) => variant.clone(),
                Some(other) => {
                    return Err(format!(
                        "cli case {:?} names the plan variant {other}, which is not a variant \
                         name",
                        case.name
                    ));
                }
            };
            plan_fixture(home, &case.name, &variant)
        }
        other => Err(format!(
            "cli case {:?} names the cwd {other:?}, which is not a cwd fixture",
            case.name
        )),
    }
}

/// Apply the checkout's filesystem seeds in the empty cwd owned by this sealed run.
fn checkout_fixture(case: &Case, checkout: &Path) -> Result<PathBuf, String> {
    #[cfg(not(unix))]
    if case
        .cli_seed
        .iter()
        .any(|step| step.get("symlink").is_some())
    {
        return Err("checkout link fixtures require Unix".to_owned());
    }

    let mut open = false;
    for step in &case.cli_seed {
        if step.get("http").is_some()
            || step.get("sql").is_some()
            || step["project"]
                .get("as")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.is_empty())
        {
            continue;
        }
        if !open {
            // The same name and namespace the recorder uses to register the seeded checkout.
            let namespace = uuid::uuid!("5d1e0c6a-2b47-4f0e-9a3c-7e1f2d4b6a80");
            let id = uuid::Uuid::new_v5(&namespace, case.name.as_bytes());
            let mut marker =
                serde_json::json!({"id": id.to_string(), "name": case.name.replace('/', "-")});
            if let Some(policy) = step["project"]
                .get("policy")
                .filter(|value| value.as_object().is_some_and(|policy| !policy.is_empty()))
            {
                marker["task_protection_policy"] = policy.clone();
            }
            let fixture = fixture_spec(CHECKOUT_CWD)?;
            stage_checkout_file(
                checkout,
                &serde_json::json!({
                    "path": ".gobby/project.json",
                    "text": marker.to_string(),
                    "mtime": fixture["marker_mtime"],
                }),
                false,
            )?;
            open = true;
        } else if step.get("project").is_some() {
            return Err("a case seeds its project once".to_owned());
        }
        if let Some(file) = step.get("file") {
            stage_checkout_file(checkout, file, false)?;
        } else if let Some(link) = step.get("symlink") {
            stage_checkout_file(checkout, link, true)?;
        } else if step.get("git").is_some() {
            return Err("the checkout cwd fixture cannot replay a git history seed".to_owned());
        }
    }
    if !open {
        return Err("names the checkout cwd fixture, but has no seeded checkout".to_owned());
    }
    Ok(checkout.to_path_buf())
}

fn checkout_path(root: &Path, base: &Path, text: &str) -> Result<PathBuf, String> {
    let refused = || format!("seed path {text:?} lies outside the checkout");
    let path = Path::new(text);
    if text.is_empty() || path.is_absolute() {
        return Err(refused());
    }
    let joined = base.join(path);
    let relative = joined.strip_prefix(root).map_err(|_| refused())?;
    let mut resolved = root.to_path_buf();
    for part in relative.components() {
        match part {
            Component::CurDir => continue,
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                resolved.push(name);
                match resolved.symlink_metadata() {
                    Ok(metadata) if metadata.is_symlink() => {
                        resolved = resolved.canonicalize().map_err(|error| error.to_string())?;
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.to_string()),
                }
            }
            _ => return Err(refused()),
        }
        if !resolved.starts_with(root) {
            return Err(refused());
        }
    }
    Ok(joined)
}

#[cfg(unix)]
fn stage_checkout_file(root: &Path, seed: &Value, link: bool) -> Result<(), String> {
    let path = checkout_path(root, root, seed["path"].as_str().unwrap_or_default())?;
    let parent = path
        .parent()
        .ok_or_else(|| "seed path has no parent".to_owned())?;
    let mtime = seed["mtime"]
        .as_str()
        .and_then(|text| {
            time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).ok()
        })
        .ok_or_else(|| "seed mtime must be an aware ISO 8601 instant".to_owned())?;
    let link_target = if link {
        let target = seed["target"].as_str().unwrap_or_default();
        checkout_path(root, parent, target)?;
        Some(target)
    } else {
        None
    };
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    if let Some(target) = link_target {
        std::os::unix::fs::symlink(target, &path).map_err(|error| error.to_string())?;
    } else {
        std::fs::write(&path, seed["text"].as_str().unwrap_or_default())
            .map_err(|error| error.to_string())?;
    }
    let path = CString::new(path.as_os_str().as_bytes()).map_err(|error| error.to_string())?;
    let stamp = libc::timespec {
        tv_sec: mtime.unix_timestamp(),
        tv_nsec: mtime.nanosecond().into(),
    };
    let times = [stamp, stamp];
    // SAFETY: path is NUL-terminated and times holds both timestamps for the duration of the call.
    let result = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            path.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    Ok(())
}

#[cfg(not(unix))]
fn stage_checkout_file(root: &Path, seed: &Value, link: bool) -> Result<(), String> {
    use std::io::Write as _;

    if link {
        return Err("checkout link fixtures require Unix".to_owned());
    }
    let path = checkout_path(root, root, seed["path"].as_str().unwrap_or_default())?;
    let parent = path
        .parent()
        .ok_or_else(|| "seed path has no parent".to_owned())?;
    let mtime = seed["mtime"]
        .as_str()
        .and_then(|text| {
            time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).ok()
        })
        .ok_or_else(|| "seed mtime must be an aware ISO 8601 instant".to_owned())?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let mut file = std::fs::File::create(&path).map_err(|error| error.to_string())?;
    file.write_all(seed["text"].as_str().unwrap_or_default().as_bytes())
        .map_err(|error| error.to_string())?;
    let mtime = std::time::SystemTime::from(mtime);
    file.set_times(
        std::fs::FileTimes::new()
            .set_accessed(mtime)
            .set_modified(mtime),
    )
    .map_err(|error| error.to_string())
}
