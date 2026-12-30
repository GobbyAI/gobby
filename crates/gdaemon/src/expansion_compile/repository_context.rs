use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::os::fd::OwnedFd;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_core::checkout_paths::Target;
use gobby_core::config::{decode_dynamic_segment, exact_key_default};
use gobby_core::family::ConfigEpoch;
use gobby_core::git_checkout::{CheckoutIdentity, clean_git};
use gobby_core::git_child::run_git_in_held_directory_capped;
use gobby_core::held_directory;
use gobby_core::postgres_pool::Pool;
use gobby_core::project_metadata::{self, MAX_LOCK_WAIT};
use gobby_plans::expansion_runs::ExpansionRun;
use gobby_plans::guarded_files::MAX_CHECKOUT_SOURCE_BYTES;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::checkout::{CheckoutLookup, CheckoutPin};
use super::contract::{PLAN_CHECKOUT_OPTION, resolve_root};
use super::inputs::ParentTask;

const FILE_COUNT_LIMIT: usize = 8;
const INDEX_OUTPUT_LIMIT: u64 = 32 * 1024 * 1024;
const INDEX_TIMEOUT: Duration = Duration::from_secs(5);
const FILE_BYTES_KEY: &str = "gobby-tasks.expansion.repository_context_file_max_bytes";
const TOTAL_BYTES_KEY: &str = "gobby-tasks.expansion.repository_context_total_max_bytes";
const REQUIRED: &str = "model-backed expansion requires guarded repository context";

pub(crate) const REPOSITORY_CHECKOUT_OPTION: &str = "repository_checkout";

#[derive(Clone, Copy)]
struct ByteLimits {
    per_file: usize,
    total: usize,
}

struct FileContext {
    prompt: String,
    omitted: usize,
}

struct HeldRepository {
    root: OwnedFd,
    identity: CheckoutIdentity,
    verification: Option<Map<String, Value>>,
}

impl HeldRepository {
    fn open(registered: &Path, project: Uuid) -> Result<Self> {
        let root = held_directory::open(registered)?;
        let canonical = registered.canonicalize()?;
        ensure!(held_directory::still_names(&canonical, &root), REQUIRED);
        let identity = CheckoutIdentity::observe(&canonical, &root)?;
        let guard = project_metadata::lock_in(&root, &canonical, MAX_LOCK_WAIT)
            .map_err(|_| anyhow::anyhow!(REQUIRED))?;
        let marker = guard
            .read_bounded(MAX_CHECKOUT_SOURCE_BYTES)
            .map_err(|_| anyhow::anyhow!(REQUIRED))?
            .context(REQUIRED)?;
        let project = project.to_string();
        ensure!(
            marker
                .get("id")
                .or_else(|| marker.get("project_id"))
                .and_then(Value::as_str)
                == Some(project.as_str()),
            REQUIRED
        );
        let verification = marker
            .get("verification")
            .and_then(Value::as_object)
            .cloned();
        Ok(Self {
            root: root.into(),
            identity,
            verification,
        })
    }
}

pub(super) async fn preflight(
    pool: &Pool,
    machine: Uuid,
    project: Uuid,
    caller: Uuid,
) -> Result<Value> {
    let (root, _, id) = resolve_root(pool, machine, project, Some(caller), PathBuf::new()).await?;
    tokio::task::spawn_blocking(move || {
        let repository = HeldRepository::open(&root, project)?;
        let pin = CheckoutPin::capture_path(id, repository.identity.root_path());
        Ok(serde_json::to_value(pin)?)
    })
    .await?
}

async fn registered_repository(
    pool: &Pool,
    machine: Uuid,
    run: &ExpansionRun,
) -> Result<HeldRepository> {
    let project = run.project_id;
    let key = if run.plan_file.is_some() {
        PLAN_CHECKOUT_OPTION
    } else {
        REPOSITORY_CHECKOUT_OPTION
    };
    let raw_pin = run
        .options
        .as_ref()
        .and_then(|options| options.get(key))
        .context(REQUIRED)?;
    let pin = serde_json::from_value::<CheckoutPin>(raw_pin.clone())?;
    let registered = pool
        .read_snapshot(async |tx| {
            pin.id
                .registered_root(tx, project, machine, CheckoutLookup::Read)
                .await
        })
        .await?;
    tokio::task::spawn_blocking(move || {
        let repository = HeldRepository::open(&registered, project)?;
        ensure!(
            CheckoutPin::capture_path(pin.id, repository.identity.root_path()) == pin,
            REQUIRED
        );
        Ok(repository)
    })
    .await?
}

pub(super) async fn build_prompt_context(
    pool: &Pool,
    machine: Uuid,
    run: &ExpansionRun,
    parent: &ParentTask,
    epoch: &ConfigEpoch,
) -> Result<String> {
    let repository = registered_repository(pool, machine, run)
        .await
        .map_err(|_| anyhow::anyhow!(REQUIRED))?;
    let index = TrackedFiles::load(&repository.root).await?;
    let untracked_tests = list_files(&repository.root, &["--others", "--", "tests"]).await?;
    let task_text = format!(
        "{}\n{}\n{}",
        parent.title,
        parent.description,
        parent.validation_criteria.as_deref().unwrap_or_default()
    );
    let limits = ByteLimits {
        per_file: positive_bytes(epoch, FILE_BYTES_KEY)?,
        total: positive_bytes(epoch, TOTAL_BYTES_KEY)?,
    };
    let commands = verification_lines(repository.verification.as_ref(), epoch);
    let files = tokio::task::spawn_blocking(move || {
        let mentioned = mentioned_paths(&task_text);
        let related = related_tests(&task_text, &index, &untracked_tests);
        let files = collect(&repository.root, &index, &mentioned, &related, limits);
        ensure!(repository.identity.is_current(), REQUIRED);
        Ok::<_, anyhow::Error>(files)
    })
    .await??;
    tracing::debug!(target: "gobby.expansion", omitted_files = files.omitted, "Guarded repository context collected");
    let mut context = format!("Project verification commands:\n{commands}");
    if !files.prompt.is_empty() {
        context.push_str("\n\n");
        context.push_str(&files.prompt);
    }
    Ok(context)
}

fn positive_bytes(epoch: &ConfigEpoch, key: &str) -> Result<usize> {
    epoch
        .active_values
        .get(key)
        .or_else(|| exact_key_default(key))
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .filter(|value| *value > 0 && *value < usize::MAX)
        .context("invalid repository context byte limit")
}

fn verification_lines(project: Option<&Map<String, Value>>, epoch: &ConfigEpoch) -> String {
    let mut commands = BTreeMap::new();
    if let Some(project) = project {
        commands.extend(project.iter().filter_map(|(name, value)| {
            Some((
                name.clone(),
                value.as_str().filter(|value| !value.is_empty())?,
            ))
        }));
    } else {
        for (key, value) in &*epoch.active_values {
            let Some(name) = key.strip_prefix("verification_defaults.") else {
                continue;
            };
            let Some(command) = value.as_str().filter(|value| !value.is_empty()) else {
                continue;
            };
            let name = match name.strip_prefix("custom.") {
                Some(name) => match decode_dynamic_segment(name) {
                    Ok(name) => name,
                    Err(_) => continue,
                },
                None => name.to_owned(),
            };
            commands.insert(name, command);
        }
    }
    if commands.is_empty() {
        return "- No verification commands configured.".to_owned();
    }
    commands
        .into_iter()
        .map(|(name, command)| format!("- `{name}`: `{command}`"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn mentioned_paths(text: &str) -> Vec<&str> {
    let known = exact_key_default("gobby-tasks.file_extraction.known_files")
        .and_then(Value::as_array)
        .map(Vec::as_slice);
    let mut paths = Vec::new();
    for (index, section) in text.split('`').enumerate() {
        if index % 2 == 1 && path_mention(section, true, known) {
            paths.push(section.strip_prefix("./").unwrap_or(section));
            continue;
        }
        paths.extend(
            section
                .split(|ch: char| ch.is_whitespace() || "'\"()[]{}<>,;|".contains(ch))
                .map(|token| token.trim_end_matches(['.', ':']))
                .filter(|token| path_mention(token, false, known))
                .map(|token| token.strip_prefix("./").unwrap_or(token)),
        );
    }
    paths
}

fn path_mention(token: &str, quoted: bool, known: Option<&[Value]>) -> bool {
    if token.contains("://") || token.starts_with("www.") {
        return false;
    }
    let Some(name) = Path::new(token).file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if known.is_some_and(|files| files.iter().any(|file| file.as_str() == Some(name))) {
        return true;
    }
    if quoted || token.starts_with("./") || token.starts_with('/') {
        return token.contains('/') || name.contains('.');
    }
    if let Some((prefix, _)) = token.split_once('/') {
        return name.contains('.')
            || matches!(
                prefix,
                "src"
                    | "test"
                    | "tests"
                    | "lib"
                    | "config"
                    | "script"
                    | "scripts"
                    | "doc"
                    | "docs"
                    | "bin"
                    | "pkg"
                    | "internal"
                    | "cmd"
            );
    }
    sensitive_name(name)
        || name.rsplit_once('.').is_some_and(|(_, extension)| {
            matches!(
                extension,
                "py" | "ts"
                    | "js"
                    | "json"
                    | "yaml"
                    | "yml"
                    | "toml"
                    | "md"
                    | "go"
                    | "rs"
                    | "cfg"
                    | "ini"
                    | "sh"
            )
        })
}

fn related_tests<'a>(text: &str, index: &'a TrackedFiles, untracked: &'a [u8]) -> Vec<&'a str> {
    let mut selected = HashSet::new();
    let terms: Vec<_> = search_terms(text)
        .into_iter()
        .filter(|term| selected.insert(term.clone()))
        .take(24)
        .collect();
    let mut matches: Vec<_> = index
        .regular
        .iter()
        .chain(&index.other)
        .map(String::as_str)
        .chain(nul_entries(untracked))
        .filter(|path| {
            path.starts_with("tests/")
                && path.rsplit('/').next().is_some_and(|name| {
                    (name.starts_with("test_") && name.ends_with(".py"))
                        || name.ends_with("_test.py")
                })
        })
        .filter_map(|path| {
            let folded = path.to_ascii_lowercase();
            let words: HashSet<_> = search_terms(path).into_iter().collect();
            let score: usize = terms
                .iter()
                .map(|term| {
                    if words.contains(term) {
                        3
                    } else {
                        usize::from(folded.contains(term))
                    }
                })
                .sum();
            (score > 0).then_some((std::cmp::Reverse(score), path))
        })
        .collect();
    matches.sort_unstable();
    matches.into_iter().map(|(_, path)| path).collect()
}

fn search_terms(text: &str) -> Vec<String> {
    let mut split = String::with_capacity(text.len());
    let mut previous = '\0';
    for ch in text.chars() {
        if (previous.is_ascii_lowercase() || previous.is_ascii_digit()) && ch.is_ascii_uppercase() {
            split.push(' ');
        }
        split.push(ch.to_ascii_lowercase());
        previous = ch;
    }
    split
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|term| {
            term.len() >= 3
                && !term.bytes().all(|byte| byte.is_ascii_digit())
                && !matches!(
                    *term,
                    "add"
                        | "added"
                        | "all"
                        | "and"
                        | "are"
                        | "assert"
                        | "can"
                        | "check"
                        | "code"
                        | "criteria"
                        | "description"
                        | "ensure"
                        | "file"
                        | "files"
                        | "fix"
                        | "for"
                        | "from"
                        | "has"
                        | "have"
                        | "include"
                        | "includes"
                        | "into"
                        | "must"
                        | "new"
                        | "not"
                        | "pass"
                        | "passes"
                        | "read"
                        | "related"
                        | "should"
                        | "src"
                        | "that"
                        | "task"
                        | "the"
                        | "this"
                        | "test"
                        | "tests"
                        | "with"
                        | "work"
                        | "works"
                )
        })
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
async fn collect_files(root: &OwnedFd, paths: &[&str], limits: ByteLimits) -> Result<FileContext> {
    let index = TrackedFiles::load(root).await?;
    Ok(collect(root, &index, paths, &[], limits))
}

struct TrackedFiles {
    regular: HashSet<String>,
    other: HashSet<String>,
}

impl TrackedFiles {
    async fn load(root: &OwnedFd) -> Result<Self> {
        let output = list_files(root, &["--cached", "--stage"]).await?;
        let mut files = Self {
            regular: HashSet::new(),
            other: HashSet::new(),
        };
        for entry in nul_entries(&output) {
            let (metadata, path) = entry
                .split_once('\t')
                .context("invalid repository index entry")?;
            let (mode, rest) = metadata
                .split_once(' ')
                .context("invalid repository index mode")?;
            let (_, stage) = rest
                .split_once(' ')
                .context("invalid repository index stage")?;
            if stage == "0" && matches!(mode, "100644" | "100755") {
                files.regular.insert(path.to_owned());
            } else {
                files.other.insert(path.to_owned());
            }
        }
        Ok(files)
    }
}

async fn list_files(root: &OwnedFd, arguments: &[&str]) -> Result<Vec<u8>> {
    let mut command = clean_git();
    command
        .args(["ls-files", "-z", "--full-name"])
        .args(arguments);
    let output = run_git_in_held_directory_capped(root, command, INDEX_TIMEOUT, INDEX_OUTPUT_LIMIT)
        .await
        .map_err(|_| anyhow::anyhow!("repository index unavailable"))?;
    ensure!(output.status.success(), "repository index unavailable");
    Ok(output.stdout)
}

fn nul_entries(bytes: &[u8]) -> impl Iterator<Item = &str> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| std::str::from_utf8(entry).ok())
}

fn collect(
    root: &OwnedFd,
    index: &TrackedFiles,
    mentioned: &[&str],
    related: &[&str],
    limits: ByteLimits,
) -> FileContext {
    let mut seen = HashSet::new();
    let mut omissions = BTreeMap::new();
    let mut explicit_sections = Vec::new();
    let mut related_sections = Vec::new();
    let mut remaining = limits.total;
    for (from_tests, path) in mentioned
        .iter()
        .map(|path| (false, *path))
        .chain(related.iter().map(|path| (true, *path)))
    {
        let path = Path::new(path);
        if !seen.insert(path) {
            continue;
        }
        let room = explicit_sections.len() + related_sections.len() < FILE_COUNT_LIMIT;
        match read_source(root, index, path, limits.per_file, remaining, room) {
            Ok(Some(content)) => {
                remaining -= content.len();
                let section = format!("### {}\n{content}", path.display());
                if from_tests {
                    related_sections.push(section);
                } else {
                    explicit_sections.push(section);
                }
            }
            Ok(None) => {}
            Err(reason) => *omissions.entry(reason).or_insert(0usize) += 1,
        }
    }
    if !related_sections.is_empty() {
        explicit_sections.push(format!(
            "## Related existing test files\nUpdate these tests when they already cover the changed behavior.\n\n{}",
            related_sections.join("\n\n")
        ));
    }
    let omitted = omissions.values().sum();
    if omitted > 0 {
        let counts = omissions
            .into_iter()
            .map(|(reason, count)| format!("- {count} {reason}"))
            .collect::<Vec<_>>()
            .join("\n");
        explicit_sections.push(format!("Repository files omitted:\n{counts}"));
    }
    FileContext {
        prompt: explicit_sections.join("\n\n"),
        omitted,
    }
}

fn read_source(
    root: &OwnedFd,
    index: &TrackedFiles,
    path: &Path,
    per_file: usize,
    remaining: usize,
    room: bool,
) -> std::result::Result<Option<String>, &'static str> {
    if !allowed_relative(path) {
        return Err("excluded path");
    }
    if path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(sensitive_name)
    {
        return Err("sensitive name");
    }
    let normalized = path.components().collect::<std::path::PathBuf>();
    let path_key = normalized.to_str().ok_or("excluded path")?;
    if index.other.contains(path_key) {
        return Err("unreadable");
    }
    if !index.regular.contains(path_key) {
        return Err("not tracked");
    }
    if !room {
        return Err("file count limit");
    }
    let file = Target::below(root, &normalized)
        .and_then(Target::open_file)
        .map_err(|_| "unreadable")?;
    let mut bytes = Vec::new();
    file.take(per_file as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "unreadable")?;
    if bytes.len() > per_file {
        return Err("file too large");
    }
    let content = String::from_utf8(bytes).map_err(|_| "invalid UTF-8")?;
    if content.len() > remaining {
        return Err("total byte limit");
    }
    Ok((!content.is_empty()).then_some(content))
}

fn allowed_relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.components().all(|component| match component {
            Component::Normal(name) => {
                let name = name.as_encoded_bytes();
                !name.eq_ignore_ascii_case(b".git") && !name.iter().any(u8::is_ascii_control)
            }
            _ => false,
        })
}

fn sensitive_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    if matches!(name.as_str(), ".env" | ".netrc" | ".npmrc" | ".pypirc")
        || name.starts_with(".env.")
        || name.starts_with("id_")
    {
        return true;
    }
    let Some((_, extension)) = name.rsplit_once('.') else {
        return false;
    };
    matches!(extension, "pem" | "key" | "p12" | "pfx")
        || (matches!(extension, "json" | "yaml" | "yml" | "toml" | "ini" | "txt")
            && (name.contains("credential") || name.contains("secret")))
}

#[cfg(test)]
mod tests;
