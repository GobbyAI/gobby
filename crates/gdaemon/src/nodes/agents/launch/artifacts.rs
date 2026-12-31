//! Node-owned launch artifacts accessed without following replacement directories or links.

use std::{fs::File, io::Write, os::fd::OwnedFd, path::Path};

use rustix::{
    fs::{AtFlags, Dir, FileType, Mode, OFlags, fchmod, fstat, open, openat, statat, unlinkat},
    io::Errno,
};

use super::AgentState;
use crate::node_commands::{DroidMode, PromptTransport, SpawnPayload};

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const DROID_SETTINGS_NAME: &str = "droid-settings.json";
const DROID_SETTINGS: &[u8] = br#"{"hooks":{"hooksDisabled":false}}"#;

fn artifact_directory(home: &Path, namespace: &str, name: &str) -> rustix::io::Result<OwnedFd> {
    let home = open(home, DIRECTORY, Mode::empty())?;
    let root = openat(home, namespace, DIRECTORY, Mode::empty())?;
    openat(root, name, DIRECTORY, Mode::empty())
}

fn run_assets(directory: &OwnedFd, run_id: &str) -> rustix::io::Result<OwnedFd> {
    let run = openat(directory, run_id, DIRECTORY, Mode::empty())?;
    openat(run, "assets", DIRECTORY, Mode::empty())
}

/// Whether this launch hands Droid the node-owned settings file.
pub(super) fn uses_droid_settings(payload: &SpawnPayload) -> bool {
    payload.provider == "droid"
        && payload.droid_mode == DroidMode::Exec
        && payload.prompt_transport == Some(PromptTransport::PrivateV1)
}

/// The refusal for a Droid launch whose settings delivery is not verified yet.
pub(super) fn droid_refusal(payload: &SpawnPayload) -> Option<&'static str> {
    match (payload.provider.as_str(), payload.droid_mode) {
        ("droid", DroidMode::Interactive) => Some("droid_interactive_settings_unverified"),
        _ if uses_droid_settings(payload) => Some("droid_exec_stdin_unverified"),
        _ => None,
    }
}

pub(super) fn write_droid_settings(
    home: &Path,
    run_id: &str,
    assets_path: &Path,
) -> std::io::Result<String> {
    if !valid_artifact_id(run_id)
        || !assets_path.is_absolute()
        || assets_path != home.join("run/sandbox").join(run_id).join("assets")
    {
        return Err(Errno::INVAL.into());
    }
    let path = assets_path
        .join(DROID_SETTINGS_NAME)
        .into_os_string()
        .into_string()
        .map_err(|_| Errno::INVAL)?;
    let sandbox = artifact_directory(home, "run", "sandbox")?;
    let assets = run_assets(&sandbox, run_id)?;
    let info = fstat(&assets)?;
    if info.st_uid != effective_uid() || info.st_mode & 0o777 != 0o700 {
        return Err(Errno::PERM.into());
    }
    let mode = Mode::from_raw_mode(0o600);
    let fd = openat(
        &assets,
        DROID_SETTINGS_NAME,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        mode,
    )?;
    let mut file = File::from(fd);
    let written = (|| {
        fchmod(&file, mode)?;
        file.write_all(DROID_SETTINGS)?;
        file.sync_all()
    })();
    if let Err(error) = written {
        let _ = unlinkat(&assets, DROID_SETTINGS_NAME, AtFlags::empty());
        return Err(error);
    }
    Ok(path)
}

fn remove_assets(directory: &OwnedFd, run_id: &str) -> rustix::io::Result<()> {
    let result = (|| {
        let assets = run_assets(directory, run_id)?;
        if remove_file(&assets, DROID_SETTINGS_NAME).is_err() {
            tracing::warn!(target: "gobby.nodes.agents", "droid_settings_file_cleanup_failed");
        }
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
    if info.st_uid != effective_uid() {
        return Err(Errno::PERM);
    }
    match FileType::from_raw_mode(info.st_mode) {
        FileType::RegularFile | FileType::Symlink => unlinkat(directory, name, AtFlags::empty()),
        _ => Err(Errno::INVAL),
    }
}

fn effective_uid() -> libc::uid_t {
    // SAFETY: geteuid has no arguments and does not access Rust memory.
    unsafe { libc::geteuid() }
}

pub(super) fn retire(home: &Path, run_id: &str) {
    if !valid_artifact_id(run_id) {
        return;
    }
    match artifact_directory(home, "run", "sandbox") {
        Ok(directory) if remove_assets(&directory, run_id).is_err() => warn_cleanup(),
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

pub(in crate::nodes::agents) fn sweep_orphans(home: &Path, state: &AgentState) {
    sweep(home, state, "run", "sandbox", "", remove_assets);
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
