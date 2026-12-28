//! Retire node-local prompt copies without following replacement directories or links.

use std::{os::fd::OwnedFd, path::Path};

use rustix::{
    fs::{AtFlags, Dir, FileType, Mode, OFlags, open, openat, statat, unlinkat},
    io::Errno,
};

use super::AgentState;

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

fn artifact_directory(home: &Path, namespace: &str, name: &str) -> rustix::io::Result<OwnedFd> {
    let home = open(home, DIRECTORY, Mode::empty())?;
    let root = openat(home, namespace, DIRECTORY, Mode::empty())?;
    openat(root, name, DIRECTORY, Mode::empty())
}

fn remove_copy(directory: &OwnedFd, name: &str) -> rustix::io::Result<()> {
    let result = (|| {
        let run = openat(directory, name, DIRECTORY, Mode::empty())?;
        let assets = openat(run, "assets", DIRECTORY, Mode::empty())?;
        remove_file(&assets, "prompt.md")
    })();
    match result {
        Ok(()) | Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => Ok(()),
        Err(error) => Err(error),
    }
}

fn remove_file(directory: &OwnedFd, name: &str) -> rustix::io::Result<()> {
    let info = match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(info) => info,
        Err(Errno::NOENT) => return Ok(()),
        Err(error) => return Err(error),
    };
    // SAFETY: geteuid has no arguments and does not access Rust memory.
    if info.st_uid != unsafe { libc::geteuid() } {
        return Err(Errno::PERM);
    }
    match FileType::from_raw_mode(info.st_mode) {
        FileType::RegularFile | FileType::Symlink => unlinkat(directory, name, AtFlags::empty()),
        _ => Err(Errno::INVAL),
    }
}

pub(super) fn retire_prompt(home: &Path, run_id: &str) {
    if !valid_artifact_id(run_id) {
        return;
    }
    match artifact_directory(home, "run", "sandbox") {
        Ok(directory) if remove_copy(&directory, run_id).is_err() => warn_cleanup(),
        Err(error) if !matches!(error, Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => {
            warn_cleanup();
        }
        _ => {}
    }
    match artifact_directory(home, "node", "prompts") {
        Ok(directory) => {
            if remove_file(&directory, &format!("{run_id}.stdin")).is_err() {
                warn_cleanup();
            }
        }
        Err(Errno::NOENT) => {}
        Err(_) => warn_cleanup(),
    }
}

pub(super) fn valid_artifact_id(run_id: &str) -> bool {
    (1..=128).contains(&run_id.len())
        && run_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

pub(in crate::nodes::agents) fn sweep_orphan_prompts(home: &Path, state: &AgentState) {
    sweep(home, state, "run", "sandbox", "", remove_copy);
    sweep(home, state, "node", "prompts", ".stdin", remove_file);
}

fn sweep(
    home: &Path,
    state: &AgentState,
    namespace: &str,
    name: &str,
    suffix: &str,
    remove: fn(&OwnedFd, &str) -> rustix::io::Result<()>,
) {
    let Ok(directory) = artifact_directory(home, namespace, name) else {
        return;
    };
    let Ok(entries) = Dir::read_from(&directory) else {
        warn_cleanup();
        return;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            warn_cleanup();
            break;
        };
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if let Some(run_id) = name.strip_suffix(suffix)
            && valid_artifact_id(run_id)
            && !state.runs.contains_key(run_id)
            && remove(&directory, name).is_err()
        {
            warn_cleanup();
        }
    }
}

fn warn_cleanup() {
    tracing::warn!(target: "gobby.nodes.agents", "grok_prompt_file_cleanup_failed");
}
