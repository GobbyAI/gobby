use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use futures_util::future::join_all;
use gobby_core::child::{resolve_executable, LookupMode};
use gobby_core::installed_set::{self, native_bin_name, IDENTITY_STAMP_NAME};
use serde_json::Value;

use super::super::operator::escape_terminal_text;
use super::super::operator_dispatch::OperatorContext;
use super::super::rollback::python_repr;
use super::probe::{self, CaptureFailure};

const MANAGED: [&str; 4] = ["gcode", "ghook", "gterm", "gclient"];
const CODING: [(&str, &str, &str, &str); 5] = [
    (
        "agy",
        "Antigravity CLI",
        ".gemini/config/hooks.json",
        include_str!("../../../../../src/gobby/install/agy/hooks-template.json"),
    ),
    (
        "claude",
        "Claude Code",
        ".claude/settings.json",
        include_str!("../../../../../src/gobby/install/claude/hooks-template.json"),
    ),
    (
        "codex",
        "Codex CLI",
        ".codex/hooks.json",
        include_str!("../../../../../src/gobby/install/codex/hooks-template.json"),
    ),
    (
        "droid",
        "Droid CLI",
        ".factory/hooks.json",
        include_str!("../../../../../src/gobby/install/droid/hooks-template.json"),
    ),
    (
        "grok",
        "Grok CLI",
        ".grok/hooks/gobby.json",
        include_str!("../../../../../src/gobby/install/grok/hooks-template.json"),
    ),
];
const VERSION_DEADLINE: Duration = Duration::from_secs(5);
const OLLAMA_STATUS_DEADLINE: Duration = Duration::from_secs(3);
const VERSION_LIMIT: usize = 4096;
const HOOK_LIMIT: usize = 1024 * 1024;
const WORKSPACE_MANIFEST_LIMIT: usize = 64 * 1024;

pub(super) struct Versions {
    pub managed: Vec<(&'static str, String)>,
    pub coding: Vec<(&'static str, String)>,
    pub embeddings: LocalEmbeddings,
}

pub(super) struct LocalEmbeddings {
    pub ollama: Option<OllamaStatus>,
    pub lmstudio: Option<bool>,
}

pub(super) struct OllamaStatus {
    pub running: bool,
    pub version: Option<String>,
}

pub(super) fn coherence(bin_dir: &Path) -> Option<String> {
    if !bin_dir.is_absolute() {
        return Some(
            "mixed installed binary set: native bin directory must be an absolute path".into(),
        );
    }
    let mut set = installed_set::collect(bin_dir);
    if !set.mixed() {
        return None;
    }
    let stamp = bin_dir.join(IDENTITY_STAMP_NAME);
    if set.pin_error.is_some()
        && fs::metadata(&stamp).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
    {
        let stamp = python_repr(&stamp.to_string_lossy());
        return Some(format!(
            "mixed installed binary set: installed schema identity pin is unreadable: \
             [Errno 2] No such file or directory: {stamp}"
        ));
    }
    for (_, reason) in &mut set.unreadable_members {
        *reason = "schema identity probe failed".into();
    }
    Some(escape_terminal_text(&set.describe()).into_owned())
}

pub(super) async fn collect(context: &OperatorContext, data: &Value) -> Versions {
    let workspace = source_workspace(context);
    let managed = join_all(MANAGED.into_iter().map(|name| async move {
        let local = context.bin_dir.join(native_bin_name(name));
        let binary = if local.is_file() {
            Some(local)
        } else {
            resolve(context, name)
        };
        let (version, stale) = tokio::join!(
            async {
                match binary.as_deref() {
                    Some(path) => read_version(context, path, "--version").await,
                    None => Err(CaptureFailure::Unavailable),
                }
            },
            source_stale(context, workspace, name),
        );
        let timed_out = matches!(&version, Err(CaptureFailure::TimedOut));
        let fallback = version
            .as_ref()
            .err()
            .map_or("not installed", missing_version);
        let version = version.ok().or_else(|| {
            read_text(
                &context.bin_dir.join(format!(".{name}-version")),
                VERSION_LIMIT,
            )
        });
        let has_version = version.is_some();
        let mut detail = match (version, binary) {
            (Some(version), Some(path)) => format!("{version} ({})", path.display()),
            (Some(version), None) => version,
            _ => fallback.into(),
        };
        if has_version && stale == Some(true) {
            detail.push_str("  [stale: rebuild and install]");
        }
        if has_version && timed_out {
            detail.push_str("  version probe timed out");
        }
        (name, detail)
    }));
    let coding = join_all(
        CODING
            .into_iter()
            .map(|(name, label, hooks, template)| async move {
                let argument = if name == "grok" {
                    "version"
                } else {
                    "--version"
                };
                let version = match resolve(context, name) {
                    Some(path) => read_version(context, &path, argument).await,
                    None => Err(CaptureFailure::Unavailable),
                };
                let mut details = hook_details(context, name, hooks, template);
                let models = &data["provider_models"][name];
                if let Some(count) = models["model_count"].as_u64().filter(|count| *count > 0) {
                    let plural = if count == 1 { "" } else { "s" };
                    details.push(format!("{count} model{plural} available"));
                }
                let mut detail = version.unwrap_or_else(|error| missing_version(&error).into());
                if !details.is_empty() {
                    detail.push_str(&format!(" ({})", details.join(", ")));
                }
                (label, detail)
            }),
    );
    let (managed, coding, ollama, lmstudio) =
        tokio::join!(managed, coding, ollama(context), lmstudio(context));
    Versions {
        managed,
        coding,
        embeddings: LocalEmbeddings { ollama, lmstudio },
    }
}

fn source_workspace(context: &OperatorContext) -> Option<&Path> {
    [context.cwd.as_path(), Path::new(env!("CARGO_MANIFEST_DIR"))]
        .into_iter()
        .flat_map(Path::ancestors)
        .find(|root| {
            root.join(".git").exists()
                && root.join("Cargo.toml").is_file()
                && read_text(
                    &root.join("crates/gcore/Cargo.toml"),
                    WORKSPACE_MANIFEST_LIMIT,
                )
                .and_then(|text| toml::from_str::<toml::Value>(&text).ok())
                .and_then(|manifest| {
                    manifest
                        .get("package")?
                        .get("name")?
                        .as_str()
                        .map(|name| name == "gobby-core")
                }) == Some(true)
        })
}

async fn source_stale(context: &OperatorContext, root: Option<&Path>, name: &str) -> Option<bool> {
    let paths: &[&str] = match name {
        "gclient" => &["crates/gclient", "crates/gcore"],
        "gterm" => &["crates/gterminal"],
        _ => return None,
    };
    let root = root?;
    let git = resolve(context, "git")?;
    let installed = context.bin_dir.join(native_bin_name(name));
    let stamp = context.bin_dir.join(format!(".{name}-source-sha256"));
    let installed_at = fs::metadata(installed).ok()?.modified().ok()?;
    let confirmed_at = fs::metadata(stamp)
        .and_then(|file| file.modified())
        .unwrap_or(installed_at);
    let committed_at = probe::last_source_commit(&git, root, paths, VERSION_DEADLINE).await?;
    let installed_at = installed_at
        .max(confirmed_at)
        .duration_since(UNIX_EPOCH)
        .ok()?;
    Some(committed_at > installed_at.as_secs())
}

fn hook_path(context: &OperatorContext, cli: &str, path: &str) -> Option<PathBuf> {
    let home = context.gobby_home.parent()?;
    let override_path = |name| {
        let value = std::env::var_os(name).filter(|value| !value.is_empty())?;
        let path = Path::new(&value);
        Some(match path.strip_prefix("~") {
            Ok(rest) => home.join(rest),
            Err(_) => context.cwd.join(path),
        })
    };
    let configured = match cli {
        "agy" => override_path("GOBBY_AGY_HOOKS_FILE"),
        "droid" => override_path("GOBBY_DROID_HOOKS_FILE")
            .or_else(|| override_path("GOBBY_HOOKS_DIR").map(|dir| dir.join("hooks.json"))),
        _ => None,
    };
    Some(configured.unwrap_or_else(|| home.join(path)))
}

fn hook_details(context: &OperatorContext, cli: &str, path: &str, template: &str) -> Vec<String> {
    let installed = hook_path(context, cli, path)
        .and_then(|path| read_text(&path, HOOK_LIMIT))
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let Some(installed) = installed else {
        return Vec::new();
    };
    let mut details = Vec::new();
    let events = hook_events(&installed);
    if contains_owned_hook(events) {
        details.push("hooks installed".into());
    }
    let template = serde_json::from_str::<Value>(template).unwrap_or(Value::Null);
    if let Some(expected) = hook_events(&template).as_object() {
        let missing: Vec<_> = expected
            .keys()
            .filter(|event| !contains_owned_hook(&events[event.as_str()]))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            details.push(format!("stale hook events: {}", missing.join(", ")));
        }
    }
    details
}

fn hook_events(config: &Value) -> &Value {
    let hooks = config.get("hooks").unwrap_or(config);
    hooks
        .get("gobby")
        .filter(|nested| nested.is_object())
        .unwrap_or(hooks)
}

fn contains_owned_hook(value: &Value) -> bool {
    match value {
        Value::String(command) => command.contains("--gobby-owned"),
        Value::Object(fields) => {
            ["command", "cmd", "script"].iter().any(|field| {
                fields
                    .get(*field)
                    .and_then(Value::as_str)
                    .is_some_and(|command| command.contains("--gobby-owned"))
            }) || fields
                .values()
                .filter(|value| value.is_object() || value.is_array())
                .any(contains_owned_hook)
        }
        Value::Array(items) => items.iter().any(contains_owned_hook),
        _ => false,
    }
}

async fn ollama(context: &OperatorContext) -> Option<OllamaStatus> {
    let executable = resolve(context, "ollama")?;
    let (version, running) = tokio::join!(
        probe::capture(
            &executable,
            &["--version"],
            context,
            VERSION_DEADLINE,
            VERSION_LIMIT
        ),
        probe::succeeds(&executable, &["list"], context, OLLAMA_STATUS_DEADLINE),
    );
    let version = version
        .ok()
        .and_then(|output| semver(&String::from_utf8_lossy(&output)).map(str::to_owned));
    Some(OllamaStatus { running, version })
}

async fn lmstudio(context: &OperatorContext) -> Option<bool> {
    let executable = resolve(context, "lms")?;
    let running = probe::capture_with_stderr(
        &executable,
        &["server", "status"],
        context,
        VERSION_DEADLINE,
        VERSION_LIMIT,
    )
    .await
    .is_ok_and(|(stdout, stderr)| {
        let output = format!(
            "{}\n{}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr)
        )
        .to_ascii_lowercase();
        output.contains("running") && !output.contains("not running")
    });
    Some(running)
}

fn resolve(context: &OperatorContext, name: &str) -> Option<std::path::PathBuf> {
    resolve_executable(
        OsStr::new(name),
        &context.cwd,
        context.search_path.as_deref(),
        LookupMode::AbsolutePathOnly,
    )
    .map(std::path::PathBuf::from)
}

fn missing_version(error: &CaptureFailure) -> &'static str {
    match error {
        CaptureFailure::TimedOut => "timed out",
        CaptureFailure::Unavailable => "not installed",
    }
}

async fn read_version(
    context: &OperatorContext,
    path: &Path,
    argument: &str,
) -> Result<String, CaptureFailure> {
    let output =
        probe::capture(path, &[argument], context, VERSION_DEADLINE, VERSION_LIMIT).await?;
    let text = String::from_utf8(output).map_err(|_| CaptureFailure::Unavailable)?;
    let text = text.trim();
    if text.is_empty() {
        return Err(CaptureFailure::Unavailable);
    }
    Ok(semver(text).unwrap_or(text).to_owned())
}

fn semver(text: &str) -> Option<&str> {
    text.split(|character: char| !(character.is_ascii_digit() || character == '.'))
        .map(|part| part.trim_matches('.'))
        .find(|part| {
            let mut components = part.split('.');
            components
                .by_ref()
                .take(3)
                .filter(|component| !component.is_empty())
                .count()
                == 3
                && components.next().is_none()
        })
}

fn read_text(path: &Path, limit: usize) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let mut text = String::new();
    fs::File::open(path)
        .ok()?
        .take(limit as u64 + 1)
        .read_to_string(&mut text)
        .ok()?;
    let text = (text.len() <= limit).then(|| text.trim())?;
    (!text.is_empty()).then(|| text.to_owned())
}
