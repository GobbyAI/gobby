//! Dormant startup reconciliation for the Skills registry.

mod store;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
#[cfg(unix)]
use serde_json::json;
use uuid::Uuid;

use crate::files::{file_type, sha256_hex};
use crate::local::{BINARY_SAMPLE_BYTES, MAX_LOADED_FILE_BYTES};
use crate::model::BundledSyncReport;
use crate::parser::{ParsedSkill, parse_skill};
use crate::registry::{Failure, Registry};

const ENTRY: &str = "SKILL.md";
const PROJECT_SYNC: &str = "project_sync";
// Python skills/limits.py: combined selected entry and companion bytes.
pub(crate) const MAX_SKILL_TOTAL_BYTES: usize = 10 * 1024 * 1024;

struct Snapshot {
    document: ParsedSkill,
    source_path: String,
    files: Vec<Companion>,
}

struct Companion {
    path: String,
    kind: &'static str,
    content: String,
    hash: String,
    size: i32,
}

impl Registry {
    /// Reconcile the immutable entries supplied by the host's embedded asset tree.
    pub async fn reconcile_bundled_skills<'a>(
        &self,
        assets: impl IntoIterator<Item = (&'a str, &'a [u8])>,
        _max_content_size: Option<usize>,
    ) -> Result<BundledSyncReport, DomainError> {
        let snapshots = bundled_snapshots(assets)?;
        // Missing bundled rows retire only after the host completes the
        // instruction-reference migration, outside this publication step.
        self.pool()
            .transaction(None, async |tx| -> Result<_, Failure> {
                let rows = store::scope_rows(tx, None, true).await?;
                for snapshot in &snapshots {
                    store::publish(tx, None, &rows, snapshot).await?;
                }
                Ok(())
            })
            .await?;
        Ok(BundledSyncReport::default())
    }

    /// Reconcile a project from its already-admitted checkout.
    ///
    /// Missing rows may retire only after both the filesystem scan and the row
    /// listing succeed. Retirement compares the live row to its pre-scan revision.
    pub async fn reconcile_project_skills(
        &self,
        project_id: Uuid,
        checkout: &Path,
    ) -> Result<(), DomainError> {
        let project = Some(project_id);
        let preceding = self
            .pool()
            .transaction(None, async |tx| store::scope_rows(tx, project, false).await)
            .await
            .map_err(DomainError::internal)?;
        let checkout = checkout.to_owned();
        let (snapshots, incomplete) =
            tokio::task::spawn_blocking(move || scan_project(project_id, &checkout))
                .await
                .map_err(DomainError::internal)??;
        self.pool()
            .transaction(None, async |tx| -> Result<_, Failure> {
                let rows = store::scope_rows(tx, project, true).await?;
                let bundled = store::scope_rows(tx, None, false).await?;
                for snapshot in &snapshots {
                    if !bundled
                        .iter()
                        .any(|row| row.shadows(&snapshot.document.name))
                    {
                        store::publish(tx, project, &rows, snapshot).await?;
                    }
                }
                if incomplete.is_none() {
                    store::retire_missing(tx, &preceding, &rows, &snapshots).await?;
                }
                Ok(())
            })
            .await?;
        incomplete.map_or(Ok(()), Err)
    }
}

fn bundled_snapshots<'a>(
    assets: impl IntoIterator<Item = (&'a str, &'a [u8])>,
) -> Result<Vec<Snapshot>, DomainError> {
    let mut groups = BTreeMap::<_, BTreeMap<_, _>>::new();
    for (key, bytes) in assets {
        let Some((folder, relative)) = key
            .strip_prefix("skills/")
            .and_then(|key| key.split_once('/'))
        else {
            continue;
        };
        if !portable_key(folder) || !portable_key(relative) {
            return Err(invalid("Invalid embedded Skills asset key"));
        }
        if groups
            .entry(folder)
            .or_default()
            .insert(relative, bytes)
            .is_some()
        {
            return Err(invalid("Duplicate embedded Skills asset key"));
        }
    }
    let mut snapshots = Vec::new();
    let mut names = BTreeSet::new();
    for (folder, mut files) in groups {
        let Some(document) = files.remove(ENTRY) else {
            continue;
        };
        let mut snapshot = Snapshot::new(
            document,
            format!("gobby/install/shared/skills/{folder}/{ENTRY}"),
        )?;
        if !names.insert(snapshot.document.name.clone()) {
            return Err(invalid("Duplicate embedded skill name"));
        }
        let mut total = document.len();
        for (path, bytes) in files {
            snapshot.push_file(path, bytes, &mut total)?;
        }
        snapshots.push(snapshot);
    }
    Ok(snapshots)
}

fn portable_key(path: &str) -> bool {
    !path.contains(['\\', ':', '\0'])
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

impl Snapshot {
    fn new(document: &[u8], source_path: String) -> Result<Self, DomainError> {
        let document =
            parse_skill(document).map_err(|_| invalid("Invalid Skills startup document"))?;
        Ok(Self {
            document,
            source_path,
            files: Vec::new(),
        })
    }

    fn push_file(
        &mut self,
        path: &str,
        bytes: &[u8],
        total: &mut usize,
    ) -> Result<(), DomainError> {
        if !load_companion(path) || bytes[..bytes.len().min(BINARY_SAMPLE_BYTES)].contains(&0) {
            return Ok(());
        }
        let size = bytes.len();
        if size > MAX_LOADED_FILE_BYTES || total.saturating_add(size) > MAX_SKILL_TOTAL_BYTES {
            return Err(invalid("Skills startup files exceed the content limit"));
        }
        // PostgreSQL text cannot encode a NUL beyond the binary sample either.
        if bytes
            .get(BINARY_SAMPLE_BYTES..)
            .is_some_and(|tail| tail.contains(&0))
        {
            return Ok(());
        }
        let Ok(content) = std::str::from_utf8(bytes) else {
            return Ok(());
        };
        *total += size;
        self.files.push(Companion {
            path: path.to_owned(),
            kind: file_type(path),
            content: content.to_owned(),
            hash: sha256_hex(content),
            size: i32::try_from(size).map_err(DomainError::internal)?,
        });
        Ok(())
    }
}

pub(crate) fn load_companion(path: &str) -> bool {
    if path.split('/').any(hidden_or_cache) || path.rsplit('/').next() == Some(ENTRY) {
        return false;
    }
    let Some(extension) = Path::new(path)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
    else {
        return true;
    };
    // Python skill loader excludes these extensions before decoding companions.
    !matches!(
        extension.to_ascii_lowercase().as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "bmp"
            | "ico"
            | "svg"
            | "webp"
            | "mp3"
            | "mp4"
            | "wav"
            | "ogg"
            | "webm"
            | "woff"
            | "woff2"
            | "ttf"
            | "eot"
            | "otf"
            | "zip"
            | "tar"
            | "gz"
            | "bz2"
            | "xz"
            | "7z"
            | "pdf"
            | "doc"
            | "docx"
            | "xls"
            | "xlsx"
            | "pyc"
            | "pyo"
            | "so"
            | "dylib"
            | "dll"
            | "exe"
            | "class"
            | "jar"
            | "o"
            | "a"
    )
}

fn hidden_or_cache(part: &str) -> bool {
    part.starts_with('.') || matches!(part, "__pycache__" | "node_modules" | "__MACOSX")
}

#[cfg(unix)]
fn scan_project(
    project_id: Uuid,
    checkout: &Path,
) -> Result<(Vec<Snapshot>, Option<DomainError>), DomainError> {
    use crate::local::{EffectTarget, LocalRoot, checkout_project};
    use rustix::fs::FileType;

    let root = LocalRoot::open(project_id, project_id, EffectTarget::Standalone, checkout)
        .map_err(DomainError::internal)?;
    let verify = || {
        if checkout_project(&root).map_err(DomainError::internal)? == Some(project_id) {
            Ok(())
        } else {
            Err(DomainError::new(
                DomainErrorClass::Forbidden,
                "Skills checkout project changed",
            ))
        }
    };
    verify()?;
    let skills = Path::new(".gobby/skills");
    let dirs = root
        .list_directory(skills)
        .map_err(DomainError::internal)?
        .unwrap_or_default();
    let mut snapshots = Vec::new();
    let mut incomplete = None;
    let mut names = BTreeSet::new();
    for (folder, kind) in dirs {
        if kind == FileType::Symlink {
            incomplete
                .get_or_insert_with(|| invalid("Project Skills scan contains a linked entry"));
        }
        if kind != FileType::Directory {
            continue;
        }
        match project_snapshot(&root, checkout, &skills.join(folder)) {
            Ok(Some(snapshot)) if names.insert(snapshot.document.name.clone()) => {
                snapshots.push(snapshot)
            }
            Ok(Some(_)) => {
                incomplete.get_or_insert_with(|| invalid("Duplicate project skill name"));
            }
            Ok(None) => {}
            Err(error) => {
                incomplete.get_or_insert(error);
            }
        }
    }
    verify()?;
    Ok((snapshots, incomplete))
}

#[cfg(not(unix))]
fn scan_project(
    _project_id: Uuid,
    _checkout: &Path,
) -> Result<(Vec<Snapshot>, Option<DomainError>), DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Confined Skills scanning is unavailable",
    ))
}

#[cfg(unix)]
fn project_snapshot(
    root: &crate::local::LocalRoot,
    checkout: &Path,
    folder: &Path,
) -> Result<Option<Snapshot>, DomainError> {
    use rustix::fs::FileType;

    let files = root
        .list_directory(folder)
        .map_err(DomainError::internal)?
        .ok_or_else(|| invalid("Project skill directory changed during scan"))?;
    if !files
        .iter()
        .any(|(name, kind)| name == ENTRY && *kind == FileType::RegularFile)
    {
        if files.iter().any(|(name, _)| name == ENTRY) {
            return Err(invalid("Project skill entry is unavailable"));
        }
        return Ok(None);
    }
    let entry = folder.join(ENTRY);
    let read = |path: &Path| {
        root.select_file(path)
            .and_then(|selected| root.read(&selected))
            .map_err(DomainError::internal)
    };
    let source_path = checkout
        .join(&entry)
        .into_os_string()
        .into_string()
        .map_err(|_| invalid("Project skill path is not UTF-8"))?;
    let bytes = read(&entry)?;
    let mut total = bytes.len();
    let mut snapshot = Snapshot::new(&bytes, source_path)?;
    snapshot
        .document
        .metadata
        .get_or_insert_default()
        .insert(PROJECT_SYNC.to_owned(), json!({"owner": "gobby"}));
    let mut pending = vec![(folder.to_owned(), files)];
    while let Some((directory, entries)) = pending.pop() {
        for (name, kind) in entries {
            let name = name
                .to_str()
                .ok_or_else(|| invalid("Project skill companion path is not UTF-8"))?;
            if hidden_or_cache(name) {
                continue;
            }
            let path = directory.join(name);
            if kind == FileType::Directory {
                let nested = root
                    .list_directory(&path)
                    .map_err(DomainError::internal)?
                    .ok_or_else(|| invalid("Project skill directory changed during scan"))?;
                pending.push((path, nested));
            } else if kind == FileType::RegularFile {
                let relative = path.strip_prefix(folder).map_err(DomainError::internal)?;
                let relative = relative
                    .to_str()
                    .ok_or_else(|| invalid("Project skill companion path is not UTF-8"))?;
                if load_companion(relative) {
                    let bytes = root
                        .select_file(&path)
                        .and_then(|selected| root.read_companion(&selected))
                        .map_err(DomainError::internal)?;
                    if let Some(bytes) = bytes {
                        snapshot.push_file(relative, &bytes, &mut total)?;
                    }
                }
            }
        }
    }
    Ok(Some(snapshot))
}

fn invalid(message: &'static str) -> DomainError {
    DomainError::new(DomainErrorClass::Validation, message)
}
