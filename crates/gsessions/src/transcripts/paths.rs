use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use regex::Regex;
use serde_json::Value;

use super::parser::truthy;

const MAX_DROID_PARENTS: usize = 256;
const MAX_DROID_START_BYTES: usize = 1024 * 1024;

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

pub fn find_transcript_on_disk(
    home: &Path,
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
    if matches!(options.context, DiscoveryContext::Hook) {
        return Ok(hook_candidate(home, source, external_id, options.cwd)
            .filter(|path| readable_file(path)));
    }

    let max_age = Duration::from_secs(u64::from(days) * 86_400);
    let now = SystemTime::now();
    let recent = |path: &Path| {
        path.metadata().is_ok_and(|metadata| {
            metadata.is_file()
                && metadata
                    .modified()
                    .is_ok_and(|time| now.duration_since(time).map_or(true, |age| age <= max_age))
        })
    };
    let filename = format!("{external_id}.jsonl");
    let path = match source {
        "claude" | "droid" => {
            let provider = if source == "claude" {
                ".claude/projects"
            } else {
                ".factory/sessions"
            };
            children(&home.join(provider))
                .into_iter()
                .filter(|path| path.is_dir())
                .map(|project| project.join(&filename))
                .find(|path| recent(path))
        }
        "codex" => newest_codex_days(&home.join(".codex/sessions"))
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
        "grok" => sorted_children(&home.join(".grok/sessions"), true)
            .into_iter()
            .map(|project| project.join(external_id).join("updates.jsonl"))
            .find(|path| recent(path)),
        "agy" => Some(agy_candidate(home, external_id)).filter(|path| recent(path)),
        _ => None,
    };
    Ok(path)
}

fn hook_candidate(
    home: &Path,
    source: &str,
    external_id: &str,
    cwd: Option<&Path>,
) -> Option<PathBuf> {
    let cwd = cwd.and_then(Path::to_str).filter(|cwd| !cwd.is_empty());
    match source {
        "claude" => {
            let project = CLAUDE_PROJECT_ESCAPE.replace_all(cwd?, "-");
            Some(
                home.join(".claude/projects")
                    .join(project.as_ref())
                    .join(format!("{external_id}.jsonl")),
            )
        }
        "grok" => Some(
            home.join(".grok/sessions")
                .join(encode_cwd(cwd?))
                .join(external_id)
                .join("updates.jsonl"),
        ),
        "agy" => Some(agy_candidate(home, external_id)),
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

fn agy_candidate(home: &Path, external_id: &str) -> PathBuf {
    home.join(".gemini/antigravity-cli/brain")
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

fn readable_file(path: &Path) -> bool {
    path.is_file() && File::open(path).is_ok()
}

pub fn find_supplemental_transcripts(source: &str, path: &Path) -> Vec<PathBuf> {
    if path.extension().and_then(|suffix| suffix.to_str()) != Some("jsonl") {
        return Vec::new();
    }
    match source {
        "claude" => sorted_children(&path.with_extension("").join("subagents"), false)
            .into_iter()
            .filter(|entry| {
                entry
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("agent-") && name.ends_with(".jsonl"))
            })
            .collect(),
        "droid" => droid_parents(path).unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn droid_parents(path: &Path) -> Option<Vec<PathBuf>> {
    let parent_dir = path.parent()?;
    let directory = if parent_dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent_dir
    }
    .canonicalize()
    .ok()?;
    let primary = path.canonicalize().ok()?;
    if primary.parent() != Some(&directory) {
        return None;
    }
    let mut start = droid_start(path)?;
    let mut seen_ids = HashSet::from([path.file_stem()?.to_str()?.to_owned()]);
    let mut seen_paths = HashSet::from([primary]);
    let mut ancestry = Vec::new();
    for _ in 0..MAX_DROID_PARENTS {
        let Some(id) = start["parent"].as_str() else {
            break;
        };
        if !DROID_PARENT_ID.is_match(id) || seen_ids.contains(id) {
            break;
        }
        let candidate = parent_dir.join(format!("{id}.jsonl"));
        let Ok(resolved) = candidate.canonicalize() else {
            break;
        };
        if resolved.parent() != Some(&directory) || !seen_paths.insert(resolved) {
            break;
        }
        let Some(parent_start) = droid_start(&candidate) else {
            break;
        };
        seen_ids.insert(id.to_owned());
        ancestry.push(candidate);
        start = parent_start;
    }
    ancestry.reverse();
    Some(ancestry)
}

fn droid_start(path: &Path) -> Option<Value> {
    if !path.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut line = Vec::new();
    BufReader::new(file)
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
