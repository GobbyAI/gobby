//! Release fingerprints for Cargo workspaces.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::Value as Json;
use sha2::{Digest, Sha256};
use toml::{Table, Value};

use crate::installed_set::capture_probe_with_stdout_limit;

use super::{digest_hex, require_managed_binary};

#[cfg(test)]
mod tests;

const BUILD_INPUTS: [&str; 3] = ["Cargo.toml", "rust-toolchain.toml", ".cargo/config.toml"];
// Bound work on a single source, even if a linked regular file grows during hashing.
const SOURCE_LIMIT: u64 = 64 * 1024 * 1024;
// A Cargo document must fit in memory for parsing, unlike sources streamed into SHA-256.
const DOCUMENT_LIMIT: u64 = 8 * 1024 * 1024;
// Git may list many thousands of inputs, but a partial list cannot identify a release.
const GIT_OUTPUT_LIMIT: usize = 16 * 1024 * 1024;
// Match Python's listing deadline so a stuck Git process cannot hold release admission.
const GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Hash a managed binary's workspace source and its reachable lockfile entries.
pub fn workspace_source_identity(root: &Path, name: &str) -> Result<String, String> {
    require_managed_binary(name).map_err(|error| error.to_string())?;
    let root = fs::canonicalize(root)
        .map_err(|_| "workspace source identity unavailable; use a Git checkout")?;
    let crate_name = if name == "gterm" { "gterminal" } else { name };
    let crates = crate_closure(&root, Path::new("crates").join(crate_name))?;
    let embedded = embedded_inputs(&crates)?;
    let paths = visible_paths(&root, &crates, &embedded)?;

    let mut digest = Sha256::new();
    let mut present_embeds = BTreeSet::new();
    for path in paths {
        let is_embedded = |entry: &&PathBuf| path.starts_with(entry);
        if !is_source_path(&path) && !embedded.iter().any(|entry| path.starts_with(entry)) {
            continue;
        }
        let Some(file) = open_input(&root, &path)? else {
            continue;
        };
        present_embeds.extend(embedded.iter().filter(is_embedded));
        digest.update(posix_path(&path).as_bytes());
        digest.update(b"\0");
        digest.update(hash_source(file, &path)?);
    }
    if let Some(entry) = embedded
        .iter()
        .find(|entry| !present_embeds.contains(entry))
    {
        return Err(format!(
            "embedded path {} names no file in the checkout",
            posix_path(entry)
        ));
    }
    digest.update(locked_dependencies(&root, &crates)?);
    digest_hex(digest.finalize().into()).map_err(|error| error.to_string())
}

fn crate_closure(root: &Path, start: PathBuf) -> Result<BTreeMap<PathBuf, Table>, String> {
    let workspace = read_document(root, Path::new("Cargo.toml"))?;
    let workspace_dependencies = workspace
        .as_ref()
        .and_then(|doc| doc.get("workspace"))
        .and_then(|workspace| workspace.get("dependencies"));
    let mut pending = vec![start];
    let mut found = BTreeMap::new();
    while let Some(directory) = pending.pop() {
        if found.contains_key(&directory) {
            continue;
        }
        let path = directory.join("Cargo.toml");
        let manifest = read_document(root, &path)?
            .ok_or_else(|| format!("missing workspace manifest: {}", posix_path(&path)))?;
        let targets = manifest
            .get("target")
            .and_then(Value::as_table)
            .into_iter()
            .flat_map(|table| table.values().filter_map(Value::as_table));
        for table in std::iter::once(&manifest).chain(targets) {
            for kind in ["dependencies", "build-dependencies"] {
                let Some(dependencies) = table.get(kind).and_then(Value::as_table) else {
                    continue;
                };
                for (name, dependency) in dependencies {
                    let (base, dependency) =
                        if dependency.get("workspace").and_then(Value::as_bool) == Some(true) {
                            (
                                Path::new(""),
                                workspace_dependencies.and_then(|entries| entries.get(name)),
                            )
                        } else {
                            (directory.as_path(), Some(dependency))
                        };
                    if let Some(path) = dependency
                        .and_then(|dependency| dependency.get("path"))
                        .and_then(Value::as_str)
                    {
                        pending.push(normalize_dependency(base, path)?);
                    }
                }
            }
        }
        found.insert(directory, manifest);
    }
    Ok(found)
}

fn normalize_dependency(base: &Path, path: &str) -> Result<PathBuf, String> {
    let mut result = base.to_path_buf();
    for part in Path::new(path).components() {
        match part {
            Component::Normal(part) => result.push(part),
            Component::CurDir => {}
            Component::ParentDir if result.pop() => {}
            _ => return Err("path dependency leaves the workspace".into()),
        }
    }
    Ok(result)
}

fn embedded_inputs(crates: &BTreeMap<PathBuf, Table>) -> Result<BTreeSet<PathBuf>, String> {
    let mut embedded = BTreeSet::new();
    for (directory, manifest) in crates {
        let Some(gobby) = manifest
            .get("package")
            .and_then(|package| package.get("metadata"))
            .and_then(|metadata| metadata.get("gobby"))
        else {
            continue;
        };
        let gobby = gobby
            .as_table()
            .ok_or_else(|| format!("{}: gobby metadata must be a table", posix_path(directory)))?;
        let Some(entries) = gobby.get("embedded") else {
            continue;
        };
        let entries = entries.as_array().ok_or_else(|| {
            format!(
                "{}: embedded must be a list of paths",
                posix_path(directory)
            )
        })?;
        for entry in entries {
            let path = entry
                .as_str()
                .filter(|path| !path.is_empty())
                .map(Path::new)
                .filter(|path| {
                    path.components()
                        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
                })
                .ok_or_else(|| {
                    format!(
                        "{}: embedded entry must be a non-empty relative path without '..'",
                        posix_path(directory)
                    )
                })?;
            embedded.insert(
                path.components()
                    .filter_map(|part| match part {
                        Component::Normal(name) => Some(name),
                        _ => None,
                    })
                    .collect(),
            );
        }
    }
    Ok(embedded)
}

fn visible_paths(
    root: &Path,
    crates: &BTreeMap<PathBuf, Table>,
    embedded: &BTreeSet<PathBuf>,
) -> Result<BTreeSet<PathBuf>, String> {
    let unavailable = "workspace source identity unavailable; use a Git checkout";
    let mut command = Command::new("git");
    // Keep normal ignore configuration, but strip inherited repository and config
    // overrides. ls-files needs no hooks, external diff or executable fsmonitor.
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            command.env_remove(key);
        }
    }
    command.current_dir(root).args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=",
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
        "--",
    ]);
    for path in crates
        .keys()
        .map(PathBuf::as_path)
        .chain(BUILD_INPUTS.into_iter().map(Path::new))
        .chain(embedded.iter().map(PathBuf::as_path))
    {
        let path = if path.as_os_str().is_empty() {
            ".".into()
        } else {
            posix_path(path)
        };
        command.arg(format!(":(literal){path}"));
    }
    let output = capture_probe_with_stdout_limit(command, GIT_TIMEOUT, GIT_OUTPUT_LIMIT)
        .map_err(|_| unavailable)?;
    if !output.status.success() {
        return Err(unavailable.into());
    }
    if output.stdout.len() >= GIT_OUTPUT_LIMIT
        || (!output.stdout.is_empty() && !output.stdout.ends_with(b"\0"))
    {
        return Err("workspace source identity unavailable; Git path listing is incomplete".into());
    }
    let mut paths = BTreeSet::new();
    for name in output
        .stdout
        .split(|&byte| byte == 0)
        .filter(|name| !name.is_empty())
    {
        let name = std::str::from_utf8(name)
            .map_err(|_| "workspace source identity requires UTF-8 path names")?;
        let path = Path::new(name);
        if !path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err("Git reported a path outside the workspace".into());
        }
        paths.insert(path.to_path_buf());
    }
    Ok(paths)
}

fn is_source_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name != "tests.rs" && !name.ends_with("_tests.rs"))
        && !path.components().any(|part| {
            matches!(
                part.as_os_str().to_str(),
                Some("tests" | "benches" | "examples" | "docs")
            )
        })
}

fn posix_path(path: &Path) -> String {
    path.components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn open_input(root: &Path, relative: &Path) -> Result<Option<File>, String> {
    let path = root.join(relative);
    let input_error = |error: io::Error| {
        format!(
            "{}: cannot read release input ({})",
            posix_path(relative),
            error.kind()
        )
    };
    match fs::symlink_metadata(&path) {
        Ok(entry) if entry.is_dir() => return Ok(None),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(input_error(error)),
    }
    // The OS bounds symlink resolution and refuses cycles. Git-visible links
    // contribute the bytes of their regular target, while the digest uses the link name.
    let resolved = fs::canonicalize(path).map_err(input_error)?;
    let not_regular = || {
        format!(
            "{}: release input is not a regular file",
            posix_path(relative)
        )
    };
    if !resolved.metadata().map_err(input_error)?.is_file() {
        return Err(not_regular());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(resolved).map_err(input_error)?;
    if !file.metadata().map_err(input_error)?.is_file() {
        return Err(not_regular());
    }
    Ok(Some(file))
}

fn hash_source(file: File, relative: &Path) -> Result<[u8; 32], String> {
    let mut limited = file.take(SOURCE_LIMIT + 1);
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let read = limited.read(&mut buffer).map_err(|error| {
            format!(
                "{}: cannot hash release input ({})",
                posix_path(relative),
                error.kind()
            )
        })?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    if limited.limit() == 0 {
        return Err(format!(
            "{}: release input exceeds the fingerprint size limit",
            posix_path(relative)
        ));
    }
    Ok(digest.finalize().into())
}

fn read_document(root: &Path, relative: &Path) -> Result<Option<Table>, String> {
    let Some(file) = open_input(root, relative)? else {
        return Ok(None);
    };
    let mut text = String::new();
    let read = file
        .take(DOCUMENT_LIMIT + 1)
        .read_to_string(&mut text)
        .map_err(|error| {
            format!(
                "{}: cannot read Cargo document ({})",
                posix_path(relative),
                error.kind()
            )
        })?;
    if read as u64 > DOCUMENT_LIMIT {
        return Err(format!(
            "{}: Cargo document exceeds the fingerprint size limit",
            posix_path(relative)
        ));
    }
    text.parse()
        .map(Some)
        .map_err(|_| format!("{}: invalid Cargo TOML", posix_path(relative)))
}

fn locked_dependencies(root: &Path, crates: &BTreeMap<PathBuf, Table>) -> Result<Vec<u8>, String> {
    const INVALID_LOCK: &str = "Cargo.lock: invalid package entries";
    let Some(lock) = read_document(root, Path::new("Cargo.lock"))? else {
        return Ok(Vec::new());
    };
    let mut packages: BTreeMap<&str, Vec<(&str, &str, &Value)>> = BTreeMap::new();
    if let Some(entries) = lock.get("package") {
        for package in entries.as_array().ok_or(INVALID_LOCK)? {
            let name = package
                .get("name")
                .and_then(Value::as_str)
                .ok_or(INVALID_LOCK)?;
            let version = package
                .get("version")
                .and_then(Value::as_str)
                .ok_or(INVALID_LOCK)?;
            let source = match package.get("source") {
                Some(source) => source.as_str().ok_or(INVALID_LOCK)?,
                None => "",
            };
            packages
                .entry(name)
                .or_default()
                .push((version, source, package));
        }
    }
    let mut pending = Vec::new();
    for (path, manifest) in crates {
        let name = manifest
            .get("package")
            .and_then(|package| package.get("name"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                format!(
                    "{}: missing Cargo package name",
                    posix_path(&path.join("Cargo.toml"))
                )
            })?;
        pending.push(name);
    }
    let mut selected = BTreeMap::new();
    while let Some(reference) = pending.pop() {
        let mut parts = reference.split_whitespace();
        let name = parts.next().ok_or(INVALID_LOCK)?;
        let version = parts.next();
        let Some(matches) = packages.get(name) else {
            continue;
        };
        for &(candidate, source, package) in matches {
            if version.is_some_and(|version| version != candidate) {
                continue;
            }
            let key = format!("{name} {candidate} {source}");
            if let std::collections::btree_map::Entry::Vacant(entry) = selected.entry(key) {
                entry.insert(lock_json(package)?);
                if let Some(dependencies) = package.get("dependencies") {
                    for dependency in dependencies.as_array().ok_or(INVALID_LOCK)? {
                        pending.push(dependency.as_str().ok_or(INVALID_LOCK)?);
                    }
                }
            }
        }
    }
    let json = serde_json::to_string(&selected).map_err(|_| INVALID_LOCK)?;
    let mut ascii = String::new();
    // Python's compact, sorted JSON uses ensure_ascii, including surrogate pairs.
    for character in json.chars() {
        if character <= '\u{7e}' {
            ascii.push(character);
        } else {
            for unit in character.encode_utf16(&mut [0; 2]) {
                write!(ascii, "\\u{unit:04x}").map_err(|_| INVALID_LOCK)?;
            }
        }
    }
    Ok(ascii.into_bytes())
}

fn lock_json(value: &Value) -> Result<Json, String> {
    const INVALID_VALUE: &str = "Cargo.lock: package contains a non-JSON value";
    match value {
        Value::String(value) => Ok(Json::String(value.clone())),
        Value::Integer(value) => Ok(Json::from(*value)),
        Value::Boolean(value) => Ok(Json::Bool(*value)),
        Value::Float(value) => serde_json::Number::from_f64(*value)
            .map(Json::Number)
            .ok_or_else(|| INVALID_VALUE.to_owned()),
        Value::Array(values) => values
            .iter()
            .map(lock_json)
            .collect::<Result<_, _>>()
            .map(Json::Array),
        Value::Table(values) => {
            let sorted: BTreeMap<_, _> = values.iter().collect();
            sorted
                .into_iter()
                .map(|(key, value)| Ok((key.clone(), lock_json(value)?)))
                .collect::<Result<_, _>>()
                .map(Json::Object)
        }
        Value::Datetime(_) => Err(INVALID_VALUE.into()),
    }
}
