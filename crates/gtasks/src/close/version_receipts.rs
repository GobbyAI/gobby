//! Verify the exact legacy managed-version transformation against immutable Git objects.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use regex::Regex;
use serde_json::{Value, json};
use toml::{Table, Value as Toml};

use super::envelope_git::{Git, full_sha};

const PINS: &str = "src/gobby/install/version_pins.py";
const BINARIES: [(&str, &str); 6] = [
    ("gclient", "gclient"),
    ("gcode", "gcode"),
    ("gdaemon", "gdaemon"),
    ("ghook", "ghook"),
    ("gmcp", "gmcp"),
    ("gterm", "gterminal"),
];
const ROOT_INPUTS: [&str; 3] = ["Cargo.toml", "rust-toolchain.toml", ".cargo/config.toml"];
const NON_SOURCE: [&str; 4] = ["tests", "benches", "examples", "docs"];

pub(super) async fn admitted(repo: Option<&Git<'_>>, rows: &Value) -> Vec<Value> {
    let mut receipts = Vec::new();
    for row in rows.as_array().into_iter().flatten() {
        let (Some(sha), Some(timestamp), Some(mut facts)) =
            (row[1].as_str(), row.get(2), row[3].as_object().cloned())
        else {
            continue;
        };
        facts.remove("verified_version_transform");
        if facts.contains_key("version_bump_commit") {
            let Some(repo) = repo else { continue };
            let Some(verified) = verify(repo, sha, &facts).await else {
                continue;
            };
            if verified {
                facts.insert("verified_version_transform".to_owned(), json!(true));
            }
        }
        receipts.push(json!({"commit_sha": sha, "recorded_at": timestamp, "facts": facts}));
    }
    receipts
}

/// `Some(true)` denotes the direct source transform eligible for the policy exception.
async fn verify(repo: &Git<'_>, sha: &str, facts: &serde_json::Map<String, Value>) -> Option<bool> {
    let field = |name| facts.get(name).and_then(Value::as_str);
    let reviewed = field("reviewed_sha")?;
    let base = field("integration_base")?;
    let source = field("version_source_commit")?;
    let bump = field("version_bump_commit")?;
    if field("branch") != Some("0.5.0") || reviewed != sha || field("landed_tip") != Some(bump) {
        return None;
    }
    transform(repo, [reviewed, base, source, bump]).await
}

/// Whether the reviewed commit is itself the version source, once the bump is proven to be the
/// generated transform of that source (`verify_landing_transform`).
pub(super) async fn transform(
    repo: &Git<'_>,
    [reviewed, base, source, bump]: [&str; 4],
) -> Option<bool> {
    if [reviewed, base, source, bump]
        .iter()
        .any(|sha| sha.len() != 40 || !full_sha(sha))
    {
        return None;
    }
    if source != reviewed {
        let parents = repo
            .text(&["rev-list", "--parents", "-n", "1", source])
            .await?;
        if parents != format!("{source} {base} {reviewed}") {
            return None;
        }
        let merged = repo
            .run(&["merge-tree", "--write-tree", base, reviewed])
            .await?;
        let source_tree = repo
            .text(&["rev-parse", "--verify", &format!("{source}^{{tree}}")])
            .await?;
        if merged.lines().next() != Some(source_tree.as_str()) {
            return None;
        }
    }
    let parents = repo
        .text(&["rev-list", "--parents", "-n", "1", bump])
        .await?;
    let ancestry = repo.text(&["merge-base", base, source]).await?;
    let message = repo.run(&["show", "-s", "--format=%B", bump]).await?;
    let base_trailer = format!("Gobby-Version-Base: {base}");
    let candidate_trailer = format!("Gobby-Version-Candidate: {source}");
    if parents != format!("{bump} {source}")
        || ancestry != base
        || message.lines().filter(|line| *line == base_trailer).count() != 1
        || message
            .lines()
            .filter(|line| *line == candidate_trailer)
            .count()
            != 1
    {
        return None;
    }
    let updates = updates(repo, base, source).await?;
    let paths = diff_paths(repo, source, bump).await?;
    if updates.is_empty()
        || !paths.iter().eq(updates.keys())
        || !repo
            .run(&[
                "diff",
                "--no-ext-diff",
                "--no-renames",
                "--summary",
                source,
                bump,
            ])
            .await?
            .is_empty()
    {
        return None;
    }
    for (path, contents) in updates {
        if blob(repo, bump, &path).await? != contents {
            return None;
        }
    }
    Some(source == reviewed)
}

async fn diff_paths(repo: &Git<'_>, from: &str, to: &str) -> Option<BTreeSet<String>> {
    Some(
        repo.run(&[
            "diff",
            "--no-ext-diff",
            "--no-renames",
            "--name-only",
            "-z",
            from,
            to,
        ])
        .await?
        .split_terminator('\0')
        .map(str::to_owned)
        .collect(),
    )
}

async fn blob(repo: &Git<'_>, rev: &str, path: &str) -> Option<String> {
    repo.run(&["show", "--no-ext-diff", &format!("{rev}:{path}")])
        .await
}

async fn manifest(repo: &Git<'_>, rev: &str, path: &str) -> Option<Option<Table>> {
    if let Some(raw) = blob(repo, rev, path).await {
        return Some(Some(raw.parse().ok()?));
    }
    repo.run(&[
        "--literal-pathspecs",
        "ls-tree",
        "--full-tree",
        rev,
        "--",
        path,
    ])
    .await?
    .is_empty()
    .then_some(None)
}

async fn closure(repo: &Git<'_>, base: &str, crate_dir: &str) -> Option<BTreeMap<String, Table>> {
    let workspace = manifest(repo, base, "Cargo.toml")
        .await?
        .unwrap_or_default();
    let workspace_deps = workspace
        .get("workspace")
        .and_then(|root| root.get("dependencies"));
    let mut manifests = BTreeMap::new();
    let mut pending = vec![crate_dir.to_owned()];
    while let Some(path) = pending.pop() {
        if manifests.contains_key(&path) {
            continue;
        }
        let file = manifest(repo, base, &format!("{path}/Cargo.toml")).await??;
        let targets = file.get("target").and_then(Toml::as_table);
        for table in std::iter::once(&file).chain(
            targets
                .into_iter()
                .flat_map(|t| t.values().filter_map(Toml::as_table)),
        ) {
            for group in ["dependencies", "build-dependencies"] {
                for (name, dependency) in table
                    .get(group)
                    .and_then(Toml::as_table)
                    .into_iter()
                    .flatten()
                {
                    let (directory, dependency) =
                        if dependency.get("workspace").and_then(Toml::as_bool) == Some(true) {
                            (
                                Path::new(""),
                                workspace_deps.and_then(|deps| deps.get(name)),
                            )
                        } else {
                            (Path::new(&path), Some(dependency))
                        };
                    if let Some(relative) = dependency
                        .and_then(|dep| dep.get("path"))
                        .and_then(Toml::as_str)
                    {
                        pending.push(relative_path(&directory.join(relative))?);
                    }
                }
            }
        }
        manifests.insert(path, file);
    }
    Some(manifests)
}

fn relative_path(path: &Path) -> Option<String> {
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => (),
            Component::ParentDir if clean.pop() => (),
            _ => return None,
        }
    }
    Some(clean.to_str()?.to_owned())
}

fn package_names(manifests: &BTreeMap<String, Table>) -> Option<BTreeSet<&str>> {
    manifests
        .values()
        .map(|file| file.get("package")?.get("name")?.as_str())
        .collect()
}

fn reachable_lock<'a>(
    lock: &'a Table,
    names: BTreeSet<&'a str>,
) -> Option<BTreeMap<String, &'a Toml>> {
    let packages = lock.get("package")?.as_array()?;
    let mut selected = BTreeMap::new();
    let mut pending: Vec<&str> = names.into_iter().collect();
    while let Some(reference) = pending.pop() {
        let mut parts = reference.split_whitespace();
        let name = parts.next()?;
        let version = parts.next();
        for package in packages {
            let candidate_name = package.get("name")?.as_str()?;
            let candidate_version = package.get("version")?.as_str()?;
            if candidate_name != name || version.is_some_and(|v| v != candidate_version) {
                continue;
            }
            let source = package
                .get("source")
                .and_then(Toml::as_str)
                .unwrap_or_default();
            let key = format!("{candidate_name} {candidate_version} {source}");
            if selected.insert(key, package).is_none() {
                pending.extend(
                    package
                        .get("dependencies")
                        .and_then(Toml::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Toml::as_str),
                );
            }
        }
    }
    Some(selected)
}

async fn touches(
    repo: &Git<'_>,
    source: &str,
    manifests: &BTreeMap<String, Table>,
    changed: &BTreeSet<String>,
    before_lock: &Table,
    source_lock: &Table,
) -> Option<bool> {
    if ROOT_INPUTS.iter().any(|path| changed.contains(*path)) {
        return Some(true);
    }
    let mut after = BTreeMap::new();
    for dir in manifests.keys() {
        if let Some(file) = manifest(repo, source, &format!("{dir}/Cargo.toml")).await? {
            after.insert(dir.clone(), file);
        }
    }
    if changed.contains("Cargo.lock")
        && reachable_lock(before_lock, package_names(manifests)?)?
            != reachable_lock(source_lock, package_names(&after)?)?
    {
        return Some(true);
    }
    for file in after.values() {
        if let Some(gobby) = file
            .get("package")
            .and_then(|v| v.get("metadata"))
            .and_then(|v| v.get("gobby"))
            && let Some(paths) = gobby.as_table()?.get("embedded")
        {
            for path in paths.as_array()? {
                let path = path.as_str()?;
                if path.is_empty()
                    || Path::new(path).is_absolute()
                    || path.split('/').any(|part| part == "..")
                {
                    return None;
                }
                if changed
                    .iter()
                    .any(|changed| Path::new(changed).starts_with(path))
                {
                    return Some(true);
                }
            }
        }
    }
    Some(changed.iter().any(|path| {
        let name = path.rsplit('/').next().unwrap_or_default();
        name != "tests.rs"
            && !name.ends_with("_tests.rs")
            && !path.split('/').any(|part| NON_SOURCE.contains(&part))
            && manifests.keys().any(|dir| Path::new(path).starts_with(dir))
    }))
}

async fn updates(repo: &Git<'_>, base: &str, source: &str) -> Option<BTreeMap<String, String>> {
    let changed = diff_paths(repo, base, source).await?;
    let mut lock = blob(repo, source, "Cargo.lock").await?;
    let before_lock = manifest(repo, base, "Cargo.lock").await??;
    let source_lock = lock.parse().ok()?;
    let mut pins = blob(repo, source, PINS).await?;
    let mut updates = BTreeMap::new();
    let manifest_header = Regex::new(r"(?m)^\[").ok()?;
    for (name, directory) in BINARIES {
        let dir = format!("crates/{directory}");
        let path = format!("{dir}/Cargo.toml");
        let Some(before) = manifest(repo, base, &path).await? else {
            continue;
        };
        let manifests = closure(repo, base, &dir).await?;
        if !touches(
            repo,
            source,
            &manifests,
            &changed,
            &before_lock,
            &source_lock,
        )
        .await?
        {
            continue;
        }
        let old = before.get("package")?.get("version")?.as_str()?;
        let new = patch_bump(old)?;
        let text = blob(repo, source, &path).await?;
        let source_manifest: Table = text.parse().ok()?;
        let package = source_manifest.get("package")?;
        if package.get("version")?.as_str()? != old {
            return None;
        }
        let package_name = package.get("name")?.as_str()?;
        let start = text.find("[package]")? + "[package]".len();
        let end = manifest_header
            .find(&text[start..])
            .map_or(text.len(), |item| start + item.start());
        let updated = package_version(&text[start..end], old, &new)?;
        updates.insert(path, format!("{}{updated}{}", &text[..start], &text[end..]));
        lock = bump_lock(&lock, package_name, old, &new)?;
        pins = bump_pin(&pins, name, old, &new)?;
    }
    if !updates.is_empty() {
        updates.insert("Cargo.lock".to_owned(), lock);
        updates.insert(PINS.to_owned(), pins);
    }
    Some(updates)
}

fn patch_bump(old: &str) -> Option<String> {
    let mut parts = old.split('.');
    let [major, minor, patch] = [parts.next()?, parts.next()?, parts.next()?];
    if parts.next().is_some()
        || [major, minor, patch].into_iter().any(|part| {
            part.is_empty()
                || (part.len() > 1 && part.starts_with('0'))
                || !part.bytes().all(|byte| byte.is_ascii_digit())
        })
    {
        return None;
    }
    Some(format!(
        "{major}.{minor}.{}",
        patch.parse::<u64>().ok()?.checked_add(1)?
    ))
}

fn package_version(text: &str, old: &str, new: &str) -> Option<String> {
    let line = Regex::new(&format!(
        r#"(?m)^version[ \t]*=[ \t]*"{}"[ \t]*$"#,
        regex::escape(old)
    ))
    .ok()?;
    let mut matches = line.find_iter(text);
    let entry = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(format!(
        "{}version = \"{new}\"{}",
        &text[..entry.start()],
        &text[entry.end()..]
    ))
}

fn bump_lock(lock: &str, name: &str, old: &str, new: &str) -> Option<String> {
    let boundary = Regex::new(r"(?m)^\[\[package\]\]").ok()?;
    let starts: Vec<_> = boundary
        .find_iter(lock)
        .map(|item| item.start())
        .chain(std::iter::once(lock.len()))
        .collect();
    let mut target = None;
    for block in starts.windows(2) {
        let text = &lock[block[0]..block[1]];
        let parsed: Table = text.parse().ok()?;
        let package = parsed.get("package")?.as_array()?.first()?;
        if package.get("name")?.as_str()? == name && package.get("source").is_none() {
            if target.is_some() {
                return None;
            }
            target = Some((block[0], block[1], package_version(text, old, new)?));
        }
    }
    let (start, end, replacement) = target?;
    Some(
        format!("{}{replacement}{}", &lock[..start], &lock[end..])
            .replace(&format!("\"{name} {old}\""), &format!("\"{name} {new}\"")),
    )
}

fn bump_pin(pins: &str, name: &str, old: &str, new: &str) -> Option<String> {
    let declaration =
        Regex::new(r"(?m)^MANAGED_BIN_VERSION_PINS(?:[ \t]*:[^=\n]+)?[ \t]*=[ \t]*\{").ok()?;
    let mut matches = declaration.find_iter(pins);
    let mut offset = matches.next()?.end();
    if matches.next().is_some() {
        return None;
    }
    let trivia = Regex::new(r"^(?:[ \t\r\n]+|#[^\n]*(?:\n|$))*").ok()?;
    let quoted = Regex::new(r#"^(?:"([A-Za-z0-9.\-]+)"|'([A-Za-z0-9.\-]+)')"#).ok()?;
    let skip = |offset: usize| Some(offset + trivia.find(&pins[offset..])?.end());
    let literal = |offset: usize| {
        let match_ = quoted.captures(&pins[offset..])?;
        let token = match_.get(1).or_else(|| match_.get(2))?;
        Some((
            token.as_str(),
            offset + token.start(),
            offset + match_.get(0)?.end(),
        ))
    };
    let mut replace = None;
    loop {
        offset = skip(offset)?;
        if pins[offset..].starts_with('}') {
            break;
        }
        let (key, _, end) = literal(offset)?;
        offset = skip(end)?;
        if !pins[offset..].starts_with(':') {
            return None;
        }
        let (value, start, end) = literal(skip(offset + 1)?)?;
        if key == name {
            if value != old || replace.is_some() {
                return None;
            }
            replace = Some(start);
        }
        offset = skip(end)?;
        if pins[offset..].starts_with('}') {
            break;
        }
        if !pins[offset..].starts_with(',') {
            return None;
        }
        offset += 1;
    }
    let start = replace?;
    Some(format!(
        "{}{new}{}",
        &pins[..start],
        &pins[start + old.len()..]
    ))
}
