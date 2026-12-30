//! Dormant node-side file facts for `checkout.read`.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use gobby_core::{deployment::resolve_links, project::parse_project_id};
use gobby_workflows::seams::{LocalCheckout, MAX_SOURCE_BYTES, read_checkout_source};

use crate::node_commands::checkout_read::{
    CheckoutReadResult, EntryKind, FileEntry, FilesQuery, REPLY_BUDGET,
};

const INVALID_PAYLOAD: &str = "invalid_payload";
const NO_PROJECT_ROOT: &str = "no_project_root";
const OUTSIDE: &str = "outside";

struct RegisteredCheckout<'a> {
    root: &'a Path,
    directory: &'a std::os::fd::OwnedFd,
    project: uuid::Uuid,
}

/// The Files receiver for paths within the current project root. The command dispatcher
/// remains unchanged while the linked-checkout proof and receiver admission are built.
fn read_files(
    checkout: RegisteredCheckout<'_>,
    cwd: &Path,
    home: &Path,
    gobby_home: &Path,
    temp_dir: &Path,
    query: FilesQuery,
) -> Result<CheckoutReadResult, &'static str> {
    let _ = (checkout.root, checkout.directory, checkout.project);
    if !cwd.is_absolute()
        || query.paths.len() > 1_000
        || query.read_limit.is_some_and(|limit| limit > REPLY_BUDGET)
    {
        return Err(INVALID_PAYLOAD);
    }
    let cwd = cwd.canonicalize().map_err(|_| INVALID_PAYLOAD)?;
    if !cwd.is_dir() {
        return Err(INVALID_PAYLOAD);
    }
    let gobby_home = resolve_links(gobby_home).map_err(|_| INVALID_PAYLOAD)?;
    if private_gobby_path(&cwd, &gobby_home) {
        return Err(OUTSIDE);
    }
    let (root, project_id) = project_marker(&cwd, None, &gobby_home)?.ok_or(NO_PROJECT_ROOT)?;
    let home = resolve_links(home).map_err(|_| INVALID_PAYLOAD)?;
    let temp_dir = resolve_links(temp_dir).map_err(|_| INVALID_PAYLOAD)?;
    let local = LocalCheckout::default();
    let mut remaining = REPLY_BUDGET;
    let mut files = Vec::with_capacity(query.paths.len());
    for path in query.paths {
        let resolved = resolve_links(&cwd.join(&path)).map_err(|_| INVALID_PAYLOAD)?;
        let mut entry = FileEntry {
            path,
            resolved: path_string(&resolved)?,
            kind: EntryKind::Outside,
            checkout_root: None,
            git_common_dir: None,
            project_root: None,
            project_id: None,
            data: None,
            truncated: false,
        };
        if resolved.starts_with(&root) && !private_gobby_path(&resolved, &gobby_home) {
            fill_entry(&mut entry, &resolved, &local)?;
            if let Some((project_root, project_id)) =
                project_marker(&resolved, Some(&root), &gobby_home)?
            {
                entry.project_root = Some(path_string(&project_root)?);
                entry.project_id = Some(project_id);
            }
            if let Some(limit) = query.read_limit
                && entry.kind == EntryKind::File
            {
                fill_content(&mut entry, &resolved, limit, &mut remaining)?;
            }
        }
        files.push(entry);
    }
    Ok(CheckoutReadResult {
        root: path_string(&root)?,
        project_id,
        home: path_string(&home)?,
        temp_dir: path_string(&temp_dir)?,
        files: Some(files),
        git: None,
    })
}

fn private_gobby_path(path: &Path, gobby_home: &Path) -> bool {
    path.starts_with(gobby_home)
        && !path.starts_with(gobby_home.join("worktrees"))
        && !path.starts_with(gobby_home.join("clones"))
}

fn project_marker(
    path: &Path,
    boundary: Option<&Path>,
    gobby_home: &Path,
) -> Result<Option<(PathBuf, String)>, &'static str> {
    for ancestor in path.ancestors() {
        if boundary.is_some_and(|boundary| !ancestor.starts_with(boundary))
            || private_gobby_path(ancestor, gobby_home)
        {
            break;
        }
        let marker = ancestor.join(".gobby/project.json");
        match fs::symlink_metadata(&marker) {
            Ok(_) => {
                let raw = read_absolute(&marker, MAX_SOURCE_BYTES + 1)?.ok_or(NO_PROJECT_ROOT)?;
                if raw.len() > MAX_SOURCE_BYTES {
                    return Err(INVALID_PAYLOAD);
                }
                let text = std::str::from_utf8(&raw).map_err(|_| INVALID_PAYLOAD)?;
                let project_id = parse_project_id(text).map_err(|_| INVALID_PAYLOAD)?;
                return Ok(Some((ancestor.to_owned(), project_id)));
            }
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
            Err(_) => return Err(INVALID_PAYLOAD),
        }
    }
    Ok(None)
}

fn fill_entry(
    entry: &mut FileEntry,
    path: &Path,
    local: &LocalCheckout,
) -> Result<(), &'static str> {
    entry.kind = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => EntryKind::File,
        Ok(metadata) if metadata.is_dir() => EntryKind::Dir,
        Ok(_) => EntryKind::Other,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            EntryKind::Missing
        }
        Err(_) => return Err(INVALID_PAYLOAD),
    };
    entry.checkout_root = local
        .checkout_root(path)
        .as_deref()
        .map(path_string)
        .transpose()?;
    entry.git_common_dir = local
        .git_common_dir(path)
        .map_err(|_| INVALID_PAYLOAD)?
        .as_deref()
        .map(path_string)
        .transpose()?;
    Ok(())
}

fn fill_content(
    entry: &mut FileEntry,
    path: &Path,
    requested: u64,
    remaining: &mut u64,
) -> Result<(), &'static str> {
    let limit = usize::try_from(requested.min(*remaining)).map_err(|_| INVALID_PAYLOAD)?;
    let mut raw = read_absolute(path, limit + 1)?.ok_or(INVALID_PAYLOAD)?;
    entry.truncated = raw.len() > limit;
    raw.truncate(limit);
    *remaining -= raw.len() as u64;
    entry.data = Some(STANDARD.encode(raw));
    Ok(())
}

fn path_string(path: &Path) -> Result<String, &'static str> {
    path.to_str().map(str::to_owned).ok_or(INVALID_PAYLOAD)
}

fn read_absolute(path: &Path, limit: usize) -> Result<Option<Vec<u8>>, &'static str> {
    // Starting at the volume root also refuses links introduced above the checkout
    // after classification. The shared reader checks the held leaf before reading.
    read_checkout_source(Path::new("/"), path, limit).map_err(|_| INVALID_PAYLOAD)
}

#[cfg(test)]
mod tests;
