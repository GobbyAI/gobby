//! Node-side file facts for authenticated `checkout.read` commands.

#[cfg(test)]
mod git;

use std::fs::File;
use std::io::{self, Read as _, Write};
use std::num::NonZeroU32;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use gobby_core::admission::NodeCheckoutBinding;
use gobby_core::checkout_paths::{PathError, Target};
use gobby_core::{deployment::resolve_links, held_directory};
use rustix::fs::{AtFlags, FileType, statat};
use rustix::io::Errno;

use crate::node_commands::checkout_read::{
    CheckoutReadCommand, CheckoutReadQuery, CheckoutReadResult, EntryKind, FileEntry, FilesQuery,
    REPLY_BUDGET,
};
use crate::node_commands::skills::MAX_FRAME_BYTES;
use crate::node_commands::{
    CONTRACT_VERSION, LIST_LIMIT, OkReply, ReplyResult, ReplyTag, TrueFlag,
};
use crate::nodes::agents::{
    NodeAgents,
    checkouts::{held_marker_project, hold_registered_root},
};

const INVALID_PAYLOAD: &str = "invalid_payload";
const NO_PROJECT_ROOT: &str = "no_project_root";
const OUTSIDE: &str = "outside";

struct RegisteredCheckout<'a> {
    root: &'a Path,
    directory: &'a OwnedFd,
    project: uuid::Uuid,
    marker_limit: NonZeroU32,
}

pub(super) async fn dispatch(
    agents: &NodeAgents,
    home: &Path,
    frame: serde_json::Value,
) -> Result<serde_json::Value, &'static str> {
    let command: CheckoutReadCommand =
        serde_json::from_value(frame).map_err(|_| INVALID_PAYLOAD)?;
    let cwd = PathBuf::from(command.payload.cwd);
    if !cwd.is_absolute() {
        return Err(INVALID_PAYLOAD);
    }
    let cwd = tokio::task::spawn_blocking(move || cwd.canonicalize())
        .await
        .map_err(|_| INVALID_PAYLOAD)?
        .map_err(|_| INVALID_PAYLOAD)?;
    let (root, project) = {
        let registered = agents.registered.lock().await;
        cwd.ancestors()
            .find_map(|root| {
                registered
                    .get(root)
                    .map(|&project| (root.to_owned(), project))
            })
            .ok_or(OUTSIDE)?
    };

    let CheckoutReadQuery::Files(query) = command.payload.query else {
        return Err(INVALID_PAYLOAD);
    };
    let home = home.to_owned();
    let gobby_home = agents.home.clone();
    tokio::task::spawn_blocking(move || {
        let binding = NodeCheckoutBinding {
            root_path: root,
            marker_max_bytes: None,
        };
        let marker_limit = binding.marker_limit().ok_or(OUTSIDE)?;
        let root = &binding.root_path;
        let directory =
            hold_registered_root(&gobby_home, root, project, marker_limit).ok_or(OUTSIDE)?;
        let checkout = RegisteredCheckout {
            root,
            directory: &directory,
            project,
            marker_limit,
        };
        let result = read_files(
            checkout,
            &cwd,
            &home,
            &gobby_home,
            &std::env::temp_dir(),
            query,
        )?;
        let reply = encode_reply(result, command.request_id, MAX_FRAME_BYTES)?;
        serde_json::from_slice(&reply).map_err(|_| INVALID_PAYLOAD)
    })
    .await
    .map_err(|_| INVALID_PAYLOAD)?
}

/// The Files receiver for paths within the current project root.
fn read_files(
    checkout: RegisteredCheckout<'_>,
    cwd: &Path,
    home: &Path,
    gobby_home: &Path,
    temp_dir: &Path,
    query: FilesQuery,
) -> Result<CheckoutReadResult, &'static str> {
    // Fixed v5 bounds: src/gobby/hub/node_commands.py:31-32,282,288.
    if !cwd.is_absolute()
        || query.paths.len() > LIST_LIMIT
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
    let root = checkout.root;
    let cwd_relative = cwd.strip_prefix(root).map_err(|_| NO_PROJECT_ROOT)?;
    let held_root = File::from(
        checkout
            .directory
            .try_clone()
            .map_err(|_| INVALID_PAYLOAD)?,
    );
    let held_cwd = Target::below(checkout.directory, cwd_relative)
        .and_then(Target::directory)
        .map(File::from)
        .map_err(|_| OUTSIDE)?;
    if !held_directory::still_names(root, &held_root)
        || !held_directory::still_names(&cwd, &held_cwd)
    {
        return Err(OUTSIDE);
    }
    let (marker_root, project_id) =
        project_marker(&checkout, cwd_relative)?.ok_or(NO_PROJECT_ROOT)?;
    if !marker_root.as_os_str().is_empty()
        || project_id.parse::<uuid::Uuid>().ok() != Some(checkout.project)
    {
        return Err(OUTSIDE);
    }
    let home = resolve_links(home).map_err(|_| INVALID_PAYLOAD)?;
    let temp_dir = resolve_links(temp_dir).map_err(|_| INVALID_PAYLOAD)?;
    let mut remaining = REPLY_BUDGET;
    let mut files = Vec::with_capacity(query.paths.len());
    for path in query.paths {
        let requested = expand_user(&path, &home, &cwd)?;
        let resolved = resolve_links(&requested).map_err(|_| INVALID_PAYLOAD)?;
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
        if let Ok(relative) = resolved.strip_prefix(root)
            && !private_gobby_path(&resolved, &gobby_home)
        {
            entry.kind = entry_kind(checkout.directory, relative)?;
            if entry.kind == EntryKind::Outside {
                files.push(entry);
                continue;
            }
            if let Some(checkout_root) = git_root(checkout.directory, relative)? {
                let git_dir = checkout_root.join(".git");
                entry.checkout_root = Some(scoped_path_string(root, checkout_root)?);
                entry.git_common_dir = Some(path_string(&root.join(git_dir))?);
            }
            // The admitted root grants this read even when nested project facts are unavailable.
            if let Ok(Some((marker_root, id))) = project_marker(&checkout, relative) {
                entry.project_root = Some(scoped_path_string(root, marker_root)?);
                entry.project_id = Some(id);
            }
            if let Some(limit) = query.read_limit
                && entry.kind == EntryKind::File
            {
                let file = Target::below(checkout.directory, relative)
                    .and_then(Target::open_file)
                    .map_err(path_error)?;
                fill_content(&mut entry, file, limit, &mut remaining)?;
            }
        }
        files.push(entry);
    }
    Ok(CheckoutReadResult {
        root: path_string(root)?,
        project_id,
        home: path_string(&home)?,
        temp_dir: path_string(&temp_dir)?,
        files: Some(files),
        git: None,
    })
}

fn expand_user(raw: &str, home: &Path, cwd: &Path) -> Result<PathBuf, &'static str> {
    let Some(tilde) = raw.strip_prefix('~') else {
        return Ok(cwd.join(raw));
    };
    let (name, rest) = tilde.split_once('/').unwrap_or((tilde, ""));
    let home = if name.is_empty() {
        home.to_owned()
    } else {
        nix::unistd::User::from_name(name)
            .map_err(|_| INVALID_PAYLOAD)?
            .ok_or(INVALID_PAYLOAD)?
            .dir
    };
    if !home.is_absolute() {
        return Err(INVALID_PAYLOAD);
    }
    let rest = rest.trim_start_matches('/');
    Ok(if rest.is_empty() {
        home
    } else {
        home.join(rest)
    })
}

fn private_gobby_path(path: &Path, gobby_home: &Path) -> bool {
    path.starts_with(gobby_home)
        && !path.starts_with(gobby_home.join("worktrees"))
        && !path.starts_with(gobby_home.join("clones"))
}

fn project_marker<'a>(
    checkout: &RegisteredCheckout<'_>,
    path: &'a Path,
) -> Result<Option<(&'a Path, String)>, &'static str> {
    for ancestor in path.ancestors() {
        let marker = ancestor.join(".gobby/project.json");
        if let Some(id) = held_marker_project(checkout.directory, &marker, checkout.marker_limit)
            .map_err(path_error)?
        {
            return Ok(Some((ancestor, id)));
        }
    }
    Ok(None)
}

fn git_root<'a>(root: &OwnedFd, path: &'a Path) -> Result<Option<&'a Path>, &'static str> {
    for ancestor in path.ancestors() {
        let git = ancestor.join(".git");
        match entry_kind(root, &git)? {
            EntryKind::Missing => continue,
            EntryKind::Dir => {
                // Linked checkouts require a separate admission proof.
                let common = entry_kind(root, &git.join("commondir"))?;
                return Ok((common == EntryKind::Missing).then_some(ancestor));
            }
            _ => return Ok(None),
        }
    }
    Ok(None)
}

fn entry_kind(root: &OwnedFd, path: &Path) -> Result<EntryKind, &'static str> {
    if path.as_os_str().is_empty() {
        return Ok(EntryKind::Dir);
    }
    let (parent, leaf) = match Target::below(root, path).and_then(Target::parent) {
        Ok(entry) => entry,
        Err(PathError::Missing) => return Ok(EntryKind::Missing),
        Err(error) => return Err(path_error(error)),
    };
    match statat(&parent, &leaf, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => Ok(EntryKind::File),
            FileType::Directory => Ok(EntryKind::Dir),
            FileType::Symlink => Ok(EntryKind::Outside),
            _ => Ok(EntryKind::Other),
        },
        Err(Errno::NOENT | Errno::NOTDIR) => Ok(EntryKind::Missing),
        Err(_) => Err(INVALID_PAYLOAD),
    }
}

fn path_error(error: PathError) -> &'static str {
    match error {
        PathError::Outside => OUTSIDE,
        _ => INVALID_PAYLOAD,
    }
}

fn fill_content(
    entry: &mut FileEntry,
    file: File,
    requested: u64,
    remaining: &mut u64,
) -> Result<(), &'static str> {
    if file.metadata().map_err(|_| INVALID_PAYLOAD)?.nlink() != 1 {
        return Err(OUTSIDE);
    }
    let limit = requested.min(*remaining);
    let mut raw = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut raw)
        .map_err(|_| INVALID_PAYLOAD)?;
    let limit = usize::try_from(limit).map_err(|_| INVALID_PAYLOAD)?;
    entry.truncated = raw.len() > limit;
    raw.truncate(limit);
    *remaining -= raw.len() as u64;
    entry.data = Some(STANDARD.encode(raw));
    Ok(())
}

fn path_string(path: &Path) -> Result<String, &'static str> {
    path.to_str().map(str::to_owned).ok_or(INVALID_PAYLOAD)
}

fn scoped_path_string(root: &Path, relative: &Path) -> Result<String, &'static str> {
    if relative.as_os_str().is_empty() {
        path_string(root)
    } else {
        path_string(&root.join(relative))
    }
}

/// Encode the complete reply against the node channel's outbound message budget.
/// The raw-data budget is applied separately while reading the files.
fn encode_reply(
    result: CheckoutReadResult,
    request_id: String,
    max_frame_bytes: usize,
) -> Result<Vec<u8>, &'static str> {
    let mut reply = OkReply {
        frame_type: ReplyTag,
        v: CONTRACT_VERSION,
        request_id,
        ok: TrueFlag,
        result: ReplyResult::CheckoutRead(result),
    };
    let mut output = ReplyBuffer {
        bytes: Vec::new(),
        limit: max_frame_bytes,
    };
    if serde_json::to_writer(&mut output, &reply).is_ok() {
        return Ok(output.bytes);
    }

    // Reserve the full envelope and every entry's metadata before spending bytes on file data.
    let ReplyResult::CheckoutRead(result) = &mut reply.result else {
        return Err(INVALID_PAYLOAD);
    };
    let files = result.files.as_mut().ok_or(INVALID_PAYLOAD)?;
    let data: Vec<_> = files
        .iter_mut()
        .map(|entry| {
            let content = entry.data.as_mut().filter(|content| !content.is_empty())?;
            let truncated = std::mem::replace(&mut entry.truncated, true);
            Some((std::mem::take(content), truncated))
        })
        .collect();

    output.bytes.clear();
    serde_json::to_writer(&mut output, &reply).map_err(|_| INVALID_PAYLOAD)?;
    let mut remaining = max_frame_bytes - output.bytes.len();
    let ReplyResult::CheckoutRead(result) = &mut reply.result else {
        return Err(INVALID_PAYLOAD);
    };
    let files = result.files.as_mut().ok_or(INVALID_PAYLOAD)?;
    for (entry, saved) in files.iter_mut().zip(data) {
        let Some((mut content, truncated)) = saved else {
            continue;
        };
        // Base64 is ASCII and needs no JSON escapes. Restoring `false` costs one extra byte.
        let full_cost = content.len() + usize::from(!truncated);
        if full_cost <= remaining {
            entry.truncated = truncated;
            remaining -= full_cost;
        } else {
            // Keep complete quartets, excluding the original last quartet on truncation.
            let prefix = (remaining / 4 * 4).min(content.len().saturating_sub(4));
            content.truncate(prefix);
            remaining -= prefix;
        }
        entry.data = Some(content);
    }

    output.bytes.clear();
    serde_json::to_writer(&mut output, &reply).map_err(|_| INVALID_PAYLOAD)?;
    Ok(output.bytes)
}

struct ReplyBuffer {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for ReplyBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit - self.bytes.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
