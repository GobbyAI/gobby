use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read as _};
use std::path::Path;
use std::time::Duration;

use futures_util::future::join_all;
use gobby_core::child::{resolve_executable, LookupMode};
use gobby_core::installed_set::{self, native_bin_name, IDENTITY_STAMP_NAME};
use serde_json::Value;

use super::super::operator::escape_terminal_text;
use super::super::operator_dispatch::OperatorContext;
use super::super::rollback::python_repr;
use super::probe;

const MANAGED: [&str; 4] = ["gcode", "ghook", "gterm", "gclient"];
const CODING: [(&str, &str, &str); 5] = [
    ("agy", "Antigravity CLI", ".gemini/config/hooks.json"),
    ("claude", "Claude Code", ".claude/settings.json"),
    ("codex", "Codex CLI", ".codex/hooks.json"),
    ("droid", "Droid CLI", ".factory/hooks.json"),
    ("grok", "Grok CLI", ".grok/hooks/gobby.json"),
];
const VERSION_DEADLINE: Duration = Duration::from_secs(5);
const VERSION_LIMIT: usize = 4096;
const HOOK_LIMIT: usize = 1024 * 1024;

pub(super) struct Versions {
    pub managed: Vec<(&'static str, String)>,
    pub coding: Vec<(&'static str, String)>,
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
    let managed = join_all(MANAGED.into_iter().map(|name| async move {
        let local = context.bin_dir.join(native_bin_name(name));
        let binary = if local.is_file() {
            Some(local)
        } else {
            resolve(context, name)
        };
        let version = match binary.as_deref() {
            Some(path) => read_version(context, path, "--version").await,
            None => None,
        };
        let version = version.or_else(|| {
            read_text(
                &context.bin_dir.join(format!(".{name}-version")),
                VERSION_LIMIT,
            )
        });
        let detail = match (version, binary) {
            (Some(version), Some(path)) => format!("{version} ({})", path.display()),
            (Some(version), None) => version,
            _ => "not installed".into(),
        };
        (name, detail)
    }));
    let coding = join_all(CODING.into_iter().map(|(name, label, hooks)| async move {
        let argument = if name == "grok" {
            "version"
        } else {
            "--version"
        };
        let version = match resolve(context, name) {
            Some(path) => read_version(context, &path, argument).await,
            None => None,
        };
        let mut details = Vec::new();
        if context
            .gobby_home
            .parent()
            .and_then(|home| read_text(&home.join(hooks), HOOK_LIMIT))
            .is_some_and(|contents| contents.contains("--gobby-owned"))
        {
            details.push("hooks installed".into());
        }
        let models = &data["provider_models"][name];
        if let Some(count) = models["model_count"].as_u64().filter(|count| *count > 0) {
            let plural = if count == 1 { "" } else { "s" };
            details.push(format!("{count} model{plural} available"));
        }
        let mut detail = version.unwrap_or_else(|| "not installed".into());
        if !details.is_empty() {
            detail.push_str(&format!(" ({})", details.join(", ")));
        }
        (label, detail)
    }));
    let (managed, coding) = tokio::join!(managed, coding);
    Versions { managed, coding }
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

async fn read_version(context: &OperatorContext, path: &Path, argument: &str) -> Option<String> {
    let output =
        probe::capture(path, &[argument], context, VERSION_DEADLINE, VERSION_LIMIT).await?;
    let text = String::from_utf8(output).ok()?;
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let version = text
        .split(|character: char| !(character.is_ascii_digit() || character == '.'))
        .find(|part| {
            let components: Vec<_> = part.trim_matches('.').split('.').collect();
            components.len() == 3 && components.iter().all(|component| !component.is_empty())
        });
    Some(
        version
            .map_or(text, |version| version.trim_matches('.'))
            .into(),
    )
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
