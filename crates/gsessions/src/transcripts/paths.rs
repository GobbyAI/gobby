use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use gobby_core::family::ConfigEpoch;
use regex::Regex;
use serde_json::Value;

use super::parser::truthy;
use super::raw_read::{
    ConfinedPrimary, TranscriptFile, TranscriptReferenceError, regular_file_metadata,
};
use crate::transcript_service::{MISSING_TRANSCRIPT_PATH, configured_folder};

/// Each source, the config key that names its transcript folder, and the folder under the user's
/// home that an unset key means.
const TRANSCRIPT_FOLDERS: [(&str, &str, &str); 5] = [
    (
        "claude",
        "session_lifecycle.claude_transcript_dir",
        ".claude/projects",
    ),
    (
        "codex",
        "session_lifecycle.codex_transcript_dir",
        ".codex/sessions",
    ),
    (
        "droid",
        "session_lifecycle.droid_transcript_dir",
        ".factory/sessions",
    ),
    (
        "grok",
        "session_lifecycle.grok_transcript_dir",
        ".grok/sessions",
    ),
    (
        "agy",
        "session_lifecycle.agy_transcript_dir",
        ".gemini/antigravity-cli/brain",
    ),
];
const MAX_DROID_PARENTS: usize = 256;
const MAX_DROID_START_BYTES: usize = 1024 * 1024;
const MAX_CODEX_HEADER_BYTES: usize = 1024 * 1024;

static CLAUDE_PROJECT_ESCAPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("[^A-Za-z0-9]").expect("valid Claude project escape pattern"));
static DROID_PARENT_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A[A-Za-z0-9][A-Za-z0-9_-]*\z").expect("valid Droid parent ID pattern")
});

pub(super) fn absolute_path(path: &Path) -> io::Result<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in std::path::absolute(path)?.components() {
        if component == Component::ParentDir {
            normalized.pop();
        } else {
            normalized.push(component.as_os_str());
        }
    }
    Ok(normalized)
}

#[derive(Clone, Copy, Debug)]
pub enum DiscoveryContext {
    Hook,
    Recovery,
}

#[derive(Clone, Copy, Debug)]
pub struct DiscoveryOptions<'a> {
    pub context: DiscoveryContext,
    pub cwd: Option<&'a Path>,
    pub max_age_days: u32,
}

/// The folder each source keeps its transcripts in.
#[derive(Clone, Debug)]
pub struct TranscriptFolders([(&'static str, PathBuf); 5]);

impl TranscriptFolders {
    /// The configured folders, with `home`, the user's home, holding the unset ones.
    pub fn new(home: &Path, config: Option<&ConfigEpoch>) -> Self {
        Self(TRANSCRIPT_FOLDERS.map(|(source, key, default)| {
            let folder = configured_folder(config, key).unwrap_or_else(|| home.join(default));
            (source, folder)
        }))
    }

    /// The folders as transcript roots.
    pub fn roots(&self) -> Vec<PathBuf> {
        self.0.iter().map(|(_, folder)| folder.clone()).collect()
    }

    pub(crate) fn of(&self, source: &str) -> Option<&Path> {
        self.0
            .iter()
            .find(|(name, _)| *name == source)
            .map(|(_, folder)| folder.as_path())
    }

    /// `path`, a transcript of `source`, with its folder held inside that source's own folder.
    /// An unknown source, a folder that is missing or is itself a link, and a path that resolves
    /// outside the folder are refused.
    pub(crate) fn confine(
        &self,
        source: &str,
        path: &Path,
    ) -> Result<ConfinedPrimary, TranscriptReferenceError> {
        let root = self
            .of(source)
            .ok_or(TranscriptReferenceError::OutsideRoots)?;
        ConfinedPrimary::new(path.to_path_buf(), &[root.to_path_buf()])
    }

    /// Opens `path`, a transcript of `source`, through [`Self::confine`].
    pub(crate) fn open(
        &self,
        source: &str,
        path: &Path,
    ) -> Result<fs::File, TranscriptReferenceError> {
        self.confine(source, path)?.open()
    }
}

pub fn find_transcript_on_disk(
    folders: &TranscriptFolders,
    source: &str,
    external_id: &str,
    options: DiscoveryOptions<'_>,
) -> io::Result<Option<PathBuf>> {
    if matches!(external_id, "" | "." | "..") || external_id.contains(['/', '\\']) {
        return Ok(None);
    }
    let days = options.max_age_days;
    if days == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "max_days must be positive",
        ));
    }
    let Some(folder) = folders.of(source) else {
        return Ok(None);
    };
    if matches!(options.context, DiscoveryContext::Hook) {
        return Ok(hook_candidate(folder, source, external_id, options.cwd)
            .filter(|path| folders.open(source, path).is_ok()));
    }

    let max_age = Duration::from_secs(u64::from(days) * 86_400);
    let now = SystemTime::now();
    let recent = |path: &Path| {
        regular_file_metadata(path).is_some_and(|metadata| {
            metadata
                .modified()
                .is_ok_and(|time| now.duration_since(time).map_or(true, |age| age <= max_age))
        })
    };
    let filename = format!("{external_id}.jsonl");
    let path = match source {
        "claude" | "droid" => children(folder)
            .into_iter()
            .filter(|path| path.is_dir())
            .map(|project| project.join(&filename))
            .find(|path| recent(path)),
        "codex" => newest_codex_days(folder)
            .take(days as usize)
            .find_map(|day| {
                sorted_children(&day, false).into_iter().find(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .and_then(|name| name.strip_prefix("rollout-"))
                        .is_some_and(|name| name.ends_with(&filename))
                        && recent(path)
                })
            }),
        "grok" => sorted_children(folder, true)
            .into_iter()
            .map(|project| project.join(external_id).join("updates.jsonl"))
            .find(|path| recent(path)),
        "agy" => Some(agy_candidate(folder, external_id)).filter(|path| recent(path)),
        _ => None,
    };
    Ok(path)
}

/// A stored transcript that opens inside its source's own folder needs no discovery or
/// association update. Without folders none does.
pub fn usable_hook_transcript(
    folders: Option<&TranscriptFolders>,
    source: &str,
    path: &Path,
) -> bool {
    path != Path::new(MISSING_TRANSCRIPT_PATH)
        && folders.is_some_and(|folders| folders.open(source, path).is_ok())
}

/// Discover a local transcript without walking a provider's recovery history.
/// A Codex, Droid or AGY path must lie under that source's configured folder, with no link
/// leading out of it, and belong to the row's thread.
pub fn find_hook_transcript_replacement(
    folders: Option<&TranscriptFolders>,
    source: &str,
    external_id: &str,
    cwd: Option<&Path>,
    reported: Option<&Path>,
) -> io::Result<Option<PathBuf>> {
    let Some(folders) = folders else {
        return Ok(None);
    };
    if matches!(source, "codex" | "droid" | "agy") {
        return Ok(find_deferred_hook_transcript(
            folders,
            source,
            external_id,
            cwd,
            reported,
            None,
        ));
    }
    find_transcript_on_disk(
        folders,
        source,
        external_id,
        DiscoveryOptions {
            context: DiscoveryContext::Hook,
            cwd,
            max_age_days: 90,
        },
    )
}

/// Resolve a local deferred session's transcript using a held provider directory.
/// Prefer a session-bound reported path, then its recorded path, then bounded hook discovery.
pub fn find_deferred_hook_transcript(
    folders: &TranscriptFolders,
    source: &str,
    external_id: &str,
    cwd: Option<&Path>,
    reported: Option<&Path>,
    stored: Option<&Path>,
) -> Option<PathBuf> {
    if matches!(external_id, "" | "." | "..") || external_id.contains(['/', '\\']) {
        return None;
    }
    let root = folders.of(source)?;
    let open = |path: &Path| open_confined(root, path);
    let candidate = hook_candidate(root, source, external_id, cwd);
    let named_for_thread = |path: &Path| match source {
        "droid" => is_droid_transcript(root, path, external_id),
        _ => candidate.as_deref() == Some(path),
    };
    if let Some(path) = reported {
        let bound = if source == "codex" {
            open(path).is_some_and(|file| codex_reader_matches(file, external_id))
        } else {
            named_for_thread(path) && open(path).is_some()
        };
        if bound {
            return Some(path.to_path_buf());
        }
    }
    let reusable = |path: &Path| !matches!(source, "droid" | "agy") || named_for_thread(path);
    if let Some(path) = stored.filter(|path| reusable(path) && open(path).is_some()) {
        return Some(path.to_path_buf());
    }
    candidate.filter(|path| open(path).is_some())
}

/// `path` opened through a folder held inside `root`, or `None` when it lies outside `root`,
/// is a link, or is not a regular file.
fn open_confined(root: &Path, path: &Path) -> Option<fs::File> {
    if !path.is_absolute() || !path.starts_with(root) {
        return None;
    }
    ConfinedPrimary::new(path.to_path_buf(), &[root.to_path_buf()])
        .ok()?
        .open()
        .ok()
}

/// Whether `path` is `external_id`'s file in a project folder under `root`. Only a report names
/// that folder, so the path cannot be derived as the other layouts are.
fn is_droid_transcript(root: &Path, path: &Path, external_id: &str) -> bool {
    let Ok(inside) = path.strip_prefix(root) else {
        return false;
    };
    let mut parts = inside.components();
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(Component::Normal(_)), Some(Component::Normal(file)), None)
            if file == OsStr::new(&format!("{external_id}.jsonl"))
    )
}

fn codex_reader_matches(file: impl Read, external_id: &str) -> bool {
    let mut line = Vec::new();
    if BufReader::new(file)
        .take((MAX_CODEX_HEADER_BYTES + 1) as u64)
        .read_until(b'\n', &mut line)
        .is_err()
        || line.len() > MAX_CODEX_HEADER_BYTES
    {
        return false;
    }
    serde_json::from_slice::<Value>(&line).is_ok_and(|header| {
        header["type"] == "session_meta"
            && header["payload"]["id"] == external_id
            && header["payload"]["originator"]
                .as_str()
                .is_some_and(|originator| !originator.is_empty())
    })
}

fn hook_candidate(
    folder: &Path,
    source: &str,
    external_id: &str,
    cwd: Option<&Path>,
) -> Option<PathBuf> {
    let cwd = cwd.and_then(Path::to_str).filter(|cwd| !cwd.is_empty());
    match source {
        "claude" => {
            let project = CLAUDE_PROJECT_ESCAPE.replace_all(cwd?, "-");
            Some(
                folder
                    .join(project.as_ref())
                    .join(format!("{external_id}.jsonl")),
            )
        }
        "grok" => Some(
            folder
                .join(encode_cwd(cwd?))
                .join(external_id)
                .join("updates.jsonl"),
        ),
        "agy" => Some(agy_candidate(folder, external_id)),
        _ => None,
    }
}

fn encode_cwd(cwd: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(cwd.len());
    for byte in cwd.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 15)]));
        }
    }
    encoded
}

fn agy_candidate(folder: &Path, external_id: &str) -> PathBuf {
    folder
        .join(external_id)
        .join(".system_generated/logs/transcript_full.jsonl")
}

fn children(path: &Path) -> Vec<PathBuf> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect()
}

fn sorted_children(path: &Path, reverse: bool) -> Vec<PathBuf> {
    let mut paths = children(path);
    paths.sort_unstable();
    if reverse {
        paths.reverse();
    }
    paths
}

fn newest_codex_days(sessions: &Path) -> impl Iterator<Item = PathBuf> {
    sorted_children(sessions, true)
        .into_iter()
        .filter(|path| path.is_dir())
        .flat_map(|year| sorted_children(&year, true))
        .filter(|path| path.is_dir())
        .flat_map(|month| sorted_children(&month, true))
        .filter(|path| path.is_dir())
}

pub fn find_supplemental_transcripts(source: &str, path: &Path) -> Vec<PathBuf> {
    if path.extension().and_then(|suffix| suffix.to_str()) != Some("jsonl") {
        return Vec::new();
    }
    match source {
        "claude" => sorted_children(&path.with_extension("").join("subagents"), false)
            .into_iter()
            .filter(|entry| entry.file_name().is_some_and(is_subagent_name))
            .collect(),
        "droid" => droid_parents(path.into()).unwrap_or_default(),
        _ => Vec::new(),
    }
}

pub(super) fn is_subagent_name(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| name.starts_with("agent-") && name.ends_with(".jsonl"))
}

/// A Droid transcript's recorded ancestry, oldest first. Each parent is the file its ID names
/// beside `file`; a link is refused when it is opened.
pub(super) fn droid_parents(file: TranscriptFile<'_>) -> Option<Vec<PathBuf>> {
    let mut start = droid_start(file, file.path)?;
    let mut seen_ids = HashSet::from([file.path.file_stem()?.to_str()?.to_owned()]);
    let mut ancestry = Vec::new();
    for _ in 0..MAX_DROID_PARENTS {
        let Some(id) = start["parent"].as_str() else {
            break;
        };
        if !DROID_PARENT_ID.is_match(id) || seen_ids.contains(id) {
            break;
        }
        let candidate = file.path.with_file_name(format!("{id}.jsonl"));
        let Some(parent_start) = droid_start(file, &candidate) else {
            break;
        };
        seen_ids.insert(id.to_owned());
        ancestry.push(candidate);
        start = parent_start;
    }
    ancestry.reverse();
    Some(ancestry)
}

fn droid_start(file: TranscriptFile<'_>, path: &Path) -> Option<Value> {
    let opened = file.open_beside(path).ok()?;
    let mut line = Vec::new();
    BufReader::new(opened)
        .take((MAX_DROID_START_BYTES + 1) as u64)
        .read_until(b'\n', &mut line)
        .ok()?;
    if line.len() > MAX_DROID_START_BYTES {
        return None;
    }
    let start: Value = serde_json::from_slice(&line).ok()?;
    let id = if truthy(&start["id"]) {
        start["id"].as_str()
    } else {
        start["session_id"].as_str()
    };
    (start["type"] == "session_start" && id.is_some() && id == path.file_stem()?.to_str())
        .then_some(start)
}

#[cfg(test)]
mod tests;
