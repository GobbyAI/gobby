//! Dormant, project-scoped filesystem installer for provider hooks.

use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use gobby_core::provider_hook_config::{
    contains_gobby_hook, merge_groups, rewrite_commands, shell_quote,
};
use serde_json::{Map, Value, json};

use crate::nodes::agents::repair::{DROID_HOOK_NAMES, DROID_TEMPLATE};

mod assets;
pub(crate) mod files;
mod support;

use assets::{EmbeddedAssets, read_explicit_router};
use files::ProjectFiles;
use support::Content;

const CLAUDE_TEMPLATE: &str = include_str!("../../../src/gobby/install/claude/hooks-template.json");
const CODEX_TEMPLATE: &str = include_str!("../../../src/gobby/install/codex/hooks-template.json");
const CLAUDE_MEMORY_PROVENANCE: &str = ".claude/.gobby-auto-memory.json";
const STATUSLINE_MARKER: &str = "--gobby-owned --cli=claude --type=statusline";
const DOWNSTREAM: &str = "GOBBY_STATUSLINE_DOWNSTREAM=";

type Object = Map<String, Value>;

/// Explicit local inputs supplied by the native installer. The asset and binary
/// directories belong to the installer, while the project owns every output.
pub struct InstallPaths<'a> {
    pub assets_root: &'a Path,
    pub bin_dir: &'a Path,
    /// Optional source carrier, stored under its skill name directory.
    pub router_skill: Option<&'a Path>,
    /// Byte fingerprints of earlier managed carriers eligible for replacement.
    pub router_history: &'a [[u8; 32]],
    /// Earlier carrier names eligible for retirement after verification.
    pub retired_router_names: &'a [&'a str],
}

#[derive(Debug)]
pub enum InstallError {
    UnsupportedProvider(String),
    Failed(String),
}

impl fmt::Display for InstallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedProvider(provider) => {
                write!(formatter, "unsupported provider: {provider}")
            }
            Self::Failed(reason) => formatter.write_str(reason),
        }
    }
}

impl std::error::Error for InstallError {}

impl From<anyhow::Error> for InstallError {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(format!("{error:#}"))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Provider {
    Claude,
    Codex,
    Droid,
}

impl Provider {
    fn parse(provider: &str) -> Result<Self, InstallError> {
        match provider {
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "droid" => Ok(Self::Droid),
            _ => Err(InstallError::UnsupportedProvider(provider.to_owned())),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Droid => "droid",
        }
    }

    fn hook_file(self) -> &'static Path {
        Path::new(match self {
            Self::Claude => ".claude/settings.json",
            Self::Codex => ".codex/hooks.json",
            Self::Droid => ".factory/hooks.json",
        })
    }

    fn template(self) -> &'static str {
        match self {
            Self::Claude => CLAUDE_TEMPLATE,
            Self::Codex => CODEX_TEMPLATE,
            Self::Droid => DROID_TEMPLATE,
        }
    }
}

/// Install hooks and supporting assets in an existing worktree. This blocking
/// operation is intended for the worktree setup adapter's blocking executor.
pub fn install_project_hooks(
    project_path: &Path,
    provider: &str,
    paths: &InstallPaths<'_>,
) -> Result<Vec<PathBuf>, InstallError> {
    let provider = Provider::parse(provider)?;
    let content = if provider == Provider::Codex {
        Content::None
    } else {
        Content::Explicit {
            root: paths.assets_root,
            router: read_explicit_router(paths)?,
        }
    };
    Ok(install(project_path, provider, paths.bin_dir, &content)?)
}

/// Install project hooks using assets shipped in this daemon binary.
/// Run this blocking operation on the worktree setup adapter's blocking executor.
pub fn install_installed_project_hooks(
    project_path: &Path,
    provider: &str,
    bin_dir: &Path,
) -> Result<Vec<PathBuf>, InstallError> {
    let entries = gobby_assets::BUNDLED
        .under("")
        .chain(gobby_assets::PROVIDER_CONTENT.under(""));
    install_project_hooks_from_embedded(project_path, provider, bin_dir, entries)
}

fn install_project_hooks_from_embedded(
    project_path: &Path,
    provider: &str,
    bin_dir: &Path,
    assets: impl Iterator<Item = (&'static str, &'static [u8])>,
) -> Result<Vec<PathBuf>, InstallError> {
    let provider = Provider::parse(provider)?;
    let content = if provider == Provider::Codex {
        Content::None
    } else {
        Content::Embedded(EmbeddedAssets::prepare(provider, assets)?)
    };
    Ok(install(project_path, provider, bin_dir, &content)?)
}

fn install(
    project: &Path,
    provider: Provider,
    bin_dir: &Path,
    content: &Content<'_>,
) -> Result<Vec<PathBuf>> {
    let mut files = ProjectFiles::new(project)?;
    let ghook = shell_quote(path_text(&binary_path(bin_dir, "ghook"))?);
    let template = managed_hooks(provider, &ghook)?;
    let hook_file = provider.hook_file();
    let original = files
        .read(hook_file)
        .with_context(|| format!("read {}", hook_file.display()))?;
    let mut settings = load_hooks(&mut files, provider, original.as_deref())?;
    merge_hooks(&mut settings, template, provider)?;

    match provider {
        Provider::Claude => {
            install_claude(&mut files, content, settings, original.as_deref(), &ghook)?
        }
        Provider::Codex => files.write(hook_file, &json_bytes(&settings)?)?,
        Provider::Droid => {
            let bytes = json_bytes(&settings)?;
            if let Some(original) = original.as_deref()
                && parse_object(original).is_ok_and(|before| before != settings)
            {
                files.backup(hook_file, original)?;
            }
            files.write(hook_file, &bytes)?;
            support::install_content(&mut files, provider, content)?;
            if let Err(error) = support::install_droid_mcp(&mut files, bin_dir) {
                tracing::warn!(target: "gobby.provider_hooks", %error, "could not configure Droid project MCP");
            }
        }
    }
    Ok(files.written)
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .filter(|value| !value.contains('\0'))
        .context("invalid installer path text")
}

fn binary_path(bin_dir: &Path, name: &str) -> PathBuf {
    bin_dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

fn managed_hooks(provider: Provider, ghook: &str) -> Result<Object> {
    let mut template =
        parse_object(provider.template().as_bytes()).context("parse managed hooks template")?;
    let Some(Value::Object(mut hooks)) = template.remove("hooks") else {
        bail!("managed template has no hooks object");
    };
    if provider == Provider::Droid {
        for event in DROID_HOOK_NAMES {
            if !hooks
                .get(event)
                .and_then(Value::as_array)
                .is_some_and(|groups| !groups.is_empty())
            {
                bail!("managed Droid template has no groups for {event}");
            }
        }
    }
    let prefix = format!("{ghook} --gobby-owned");
    for (event, groups) in &mut hooks {
        let placeholder = format!("{prefix} --cli={} --type={event}", provider.name());
        rewrite_commands(groups, &prefix, &placeholder);
    }
    Ok(hooks)
}

fn parse_object(bytes: &[u8]) -> Result<Object> {
    serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("expected a JSON object"))
}

fn load_hooks(
    files: &mut ProjectFiles<'_>,
    provider: Provider,
    original: Option<&[u8]>,
) -> Result<Object> {
    let Some(original) = original else {
        return Ok(Object::new());
    };
    match parse_object(original) {
        Ok(settings) => Ok(settings),
        Err(_) if provider == Provider::Codex => {
            files.quarantine(provider.hook_file())?;
            Ok(Object::new())
        }
        Err(error) => {
            Err(error).with_context(|| format!("parse {}", provider.hook_file().display()))
        }
    }
}

fn merge_hooks(settings: &mut Object, mut template: Object, provider: Provider) -> Result<()> {
    let hooks = match provider {
        Provider::Droid => settings,
        Provider::Claude | Provider::Codex => {
            let hooks = settings.entry("hooks").or_insert_with(|| json!({}));
            if provider == Provider::Codex && !hooks.is_object() {
                *hooks = json!({});
            }
            hooks
                .as_object_mut()
                .context("hooks must be a JSON object")?
        }
    };
    if provider == Provider::Claude {
        // The project installer also retires owned handlers for events that
        // have disappeared from the current template.
        hooks.retain(|event, groups| {
            if template.contains_key(event) || !contains_gobby_hook(groups) {
                return true;
            }
            let cleaned = merge_groups(Some(std::mem::take(groups)), &[]);
            *groups = Value::Array(cleaned);
            !groups.as_array().is_some_and(Vec::is_empty)
        });
    }
    for (event, groups) in &mut template {
        let managed = groups
            .as_array()
            .context("managed hook event must contain groups")?;
        let existing = hooks
            .remove(event)
            .filter(|groups| provider != Provider::Codex || groups.is_array());
        hooks.insert(
            event.to_owned(),
            Value::Array(merge_groups(existing, managed)),
        );
    }
    Ok(())
}

fn install_claude(
    files: &mut ProjectFiles<'_>,
    content: &Content<'_>,
    mut settings: Object,
    original: Option<&[u8]>,
    ghook: &str,
) -> Result<()> {
    support::install_content(files, Provider::Claude, content)?;
    let introduce_memory = !settings.contains_key("autoMemoryEnabled");
    if introduce_memory {
        settings.insert("autoMemoryEnabled".into(), Value::Bool(false));
    }
    configure_statusline(&mut settings, ghook);
    let bytes = json_bytes(&settings)?;
    let settings_path = Provider::Claude.hook_file();
    if let Some(original) = original {
        files.backup(settings_path, original)?;
    }
    let provenance = Path::new(CLAUDE_MEMORY_PROVENANCE);
    let mut fresh_provenance = false;
    if introduce_memory {
        fresh_provenance = files.read(provenance)?.is_none();
        files.write(
            provenance,
            b"{\n  \"managed\": true,\n  \"previous\": null\n}\n",
        )?;
    }
    if let Err(error) = files.write(settings_path, &bytes) {
        if fresh_provenance {
            files
                .remove_file(provenance)
                .context("remove uncommitted auto-memory provenance")?;
        }
        return Err(error).context("write Claude project settings");
    }
    Ok(())
}

fn json_bytes(value: &Object) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn configure_statusline(settings: &mut Object, ghook: &str) {
    let existing = settings.get("statusLine").and_then(|value| {
        value
            .as_str()
            .or_else(|| value.get("command").and_then(Value::as_str))
    });
    let downstream = existing.and_then(|command| {
        if command.contains(STATUSLINE_MARKER) {
            command.strip_prefix(DOWNSTREAM).and_then(read_shell_word)
        } else {
            Some(command.to_owned())
        }
    });
    let command = match downstream.filter(|value| !value.is_empty()) {
        Some(value) => format!(
            "{DOWNSTREAM}{} {ghook} {STATUSLINE_MARKER}",
            shell_quote(&value)
        ),
        None => format!("{ghook} {STATUSLINE_MARKER}"),
    };
    settings.insert(
        "statusLine".into(),
        json!({"type": "command", "command": command}),
    );
}

// The installer emits a POSIX word using plain text or joined single-quoted
// fragments. The double-quoted apostrophe fragment is Python shlex's form.
fn read_shell_word(input: &str) -> Option<String> {
    let mut word = String::new();
    let mut quote = None;
    let mut chars = input.chars();
    while let Some(character) = chars.next() {
        if let Some(active) = quote {
            if character == active {
                quote = None;
            } else {
                word.push(character);
            }
        } else {
            match character {
                '\'' | '"' => quote = Some(character),
                '\\' => word.push(chars.next()?),
                character if character.is_whitespace() => break,
                character => word.push(character),
            }
        }
    }
    quote.is_none().then_some(word)
}

#[cfg(test)]
#[path = "provider_project_hooks/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "provider_project_hooks/codex_trust_tests.rs"]
mod codex_trust_tests;

#[cfg(test)]
fn install_codex_worktree_hooks(
    project: &Path,
    bin_dir: &Path,
    home: &Path,
) -> Result<Vec<PathBuf>, InstallError> {
    let (written, trust) = prepare_codex_worktree_trust(project, bin_dir, home)?;
    trust.publish()?;
    Ok(written)
}

#[cfg(test)]
struct PendingCodexTrust;

#[cfg(test)]
impl PendingCodexTrust {
    fn publish(self) -> Result<(), InstallError> {
        Ok(())
    }
}

#[cfg(test)]
fn prepare_codex_worktree_trust(
    project: &Path,
    bin_dir: &Path,
    _home: &Path,
) -> Result<(Vec<PathBuf>, PendingCodexTrust), InstallError> {
    let written =
        install_project_hooks_from_embedded(project, "codex", bin_dir, std::iter::empty())?;
    Ok((written, PendingCodexTrust))
}
