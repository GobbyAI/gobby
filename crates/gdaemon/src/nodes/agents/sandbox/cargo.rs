//! The sandboxed run's cargo launcher (`src/gobby/agents/sandbox_cargo.py`). A run whose
//! search path has `cargo` gets a read-only `cargo-bin/cargo` shim that execs the bundled
//! runner under the verified node, so cross-checkout builds land below the run's writable
//! target grant, plus a bash and zsh startup overlay that puts the shim back on `PATH`
//! after noninteractive startup files.

use std::{
    collections::BTreeMap,
    fmt, fs,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};

use super::paths::{text, which};
use crate::nodes::agents::repair::shell_quote;

/// The runner the shim execs, byte for byte the Python asset.
pub(super) const CARGO_RUNNER: &[u8] =
    include_bytes!("../../../../../../src/gobby/agents/sandbox_cargo_runner.mjs");

/// What one launch preparation reads.
pub(super) struct CargoLaunch<'a> {
    /// The run's private assets directory.
    pub assets: &'a Path,
    /// The verified node executable, spelled absolutely.
    pub node: &'a Path,
    /// The run's workspace checkout.
    pub workspace: &'a Path,
    /// The run's writable cargo target directory.
    pub target: &'a Path,
    /// The launch env so far, which a resumed run may carry from its predecessor.
    pub env: &'a BTreeMap<String, String>,
}

/// Why a launch cannot get its cargo shim.
#[derive(Debug)]
pub(super) enum CargoLaunchError {
    /// Python's `ValueError`: the node spelling is relative.
    RelativeNode,
    /// Writing the runner, shim or startup overlay failed.
    Io(io::Error),
}

impl fmt::Display for CargoLaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RelativeNode => {
                f.write_str("Node.js executable must have an absolute PATH spelling")
            }
            Self::Io(error) => write!(f, "cargo launcher could not be written: {error}"),
        }
    }
}

/// `sandbox_cargo_environment`: the env values that route the run's cargo through the shim,
/// or none when the search path has no cargo.
pub(super) fn sandbox_cargo_environment(
    launch: &CargoLaunch<'_>,
) -> Result<BTreeMap<String, String>, CargoLaunchError> {
    let search = launch
        .env
        .get("PATH")
        .map_or("", String::as_str)
        .split(':')
        .filter(|entry| {
            let path = Path::new(entry);
            !(path.file_name().is_some_and(|name| name == "cargo-bin")
                && path
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|name| name == "assets"))
        })
        .collect::<Vec<_>>()
        .join(":");
    let Some(cargo) = which("cargo", Some(&search)) else {
        return Ok(BTreeMap::new());
    };
    if !launch.node.is_absolute() {
        return Err(CargoLaunchError::RelativeNode);
    }
    prepare_launcher(launch, &search, &cargo).map_err(CargoLaunchError::Io)
}

fn prepare_launcher(
    launch: &CargoLaunch<'_>,
    search: &str,
    cargo: &Path,
) -> io::Result<BTreeMap<String, String>> {
    let runner = launch.assets.join("cargo-runner.mjs");
    write_asset(&runner, CARGO_RUNNER, 0o400)?;
    let directory = launch.assets.join("cargo-bin");
    private_directory(&directory)?;
    let workspace = launch.workspace.canonicalize()?;
    let arguments = [
        launch.node,
        runner.as_path(),
        cargo,
        &workspace,
        launch.target,
    ]
    .map(|path| shell_quote(&text(path)))
    .join(" ");
    let launcher = format!("#!/bin/sh\nexec {arguments} \"$@\"\n");
    write_asset(&directory.join("cargo"), launcher.as_bytes(), 0o500)?;

    let mut env = shell_environment(launch, &directory)?;
    env.insert("PATH".into(), format!("{}:{search}", text(&directory)));
    env.insert("GOBBY_SANDBOX_CARGO_WORKSPACE".into(), text(&workspace));
    env.insert("GOBBY_SANDBOX_CARGO_TARGET".into(), text(launch.target));
    Ok(env)
}

fn private_directory(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if fs::symlink_metadata(path)?.is_dir() {
                Ok(())
            } else {
                Err(error)
            }
        }
        Err(error) => Err(error),
    }
}

/// Write an asset through a fresh file. An asset already holding these bytes and this mode is
/// left in place: a live run execs its launcher, and a deferred exec scan of that path must
/// not find it deleted and recreated.
fn write_asset(path: &Path, content: &[u8], mode: u32) -> io::Result<()> {
    if asset_unchanged(path, content, mode) {
        return Ok(());
    }
    match fs::remove_file(path) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(content)?;
    file.set_permissions(fs::Permissions::from_mode(mode))
}

/// Whether `path` is, without following links, a regular file this user owns with exactly
/// `mode` and `content`. Any failure to tell reads as changed, so the asset is rewritten.
fn asset_unchanged(path: &Path, content: &[u8], mode: u32) -> bool {
    use std::io::Read as _;
    use std::os::unix::fs::MetadataExt as _;

    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    else {
        return false;
    };
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    if !metadata.is_file()
        || metadata.uid() != super::monitor::current_uid()
        || metadata.mode() & 0o7777 != mode
        || metadata.len() != content.len() as u64
    {
        return false;
    }
    let mut existing = Vec::with_capacity(content.len());
    file.take(content.len() as u64 + 1)
        .read_to_end(&mut existing)
        .is_ok_and(|_| existing == content)
}

fn shell_environment(
    launch: &CargoLaunch<'_>,
    directory: &Path,
) -> io::Result<BTreeMap<String, String>> {
    let shell_home = launch.assets.join("cargo-shell");
    private_directory(&shell_home)?;
    let original = |carried: &str, current: &str| {
        launch
            .env
            .get(carried)
            .or_else(|| launch.env.get(current))
            .map_or("", String::as_str)
    };
    let original_bash = original("GOBBY_CARGO_ORIGINAL_BASH_ENV", "BASH_ENV");
    let original_zsh = original("GOBBY_CARGO_ORIGINAL_ZDOTDIR", "ZDOTDIR");
    let bash_env = shell_home.join("bash-env");
    let restore_path = format!("export PATH={}:\"$PATH\"\n", shell_quote(&text(directory)));
    let restore_bash = format!("export BASH_ENV={}\n", shell_quote(&text(&bash_env)));
    let mut bash_content = String::new();
    if !original_bash.is_empty() {
        let original = shell_quote(original_bash);
        bash_content = format!("if [ -r {original} ]; then . {original}; fi\n");
    }
    bash_content.push_str(&restore_path);
    bash_content.push_str(&restore_bash);
    write_asset(&bash_env, bash_content.as_bytes(), 0o400)?;

    for name in [".zshenv", ".zprofile", ".zshrc", ".zlogin", ".zlogout"] {
        let original = format!("\"${{GOBBY_CARGO_ORIGINAL_ZDOTDIR:-$HOME}}/{name}\"");
        let mut content = format!(
            "if [ -n \"$GOBBY_CARGO_ORIGINAL_ZDOTDIR\" ]; then\n  export ZDOTDIR=\"$GOBBY_CARGO_ORIGINAL_ZDOTDIR\"\nelse\n  unset ZDOTDIR\nfi\nif [ -r {original} ]; then . {original}; fi\nexport GOBBY_CARGO_ORIGINAL_ZDOTDIR=\"${{ZDOTDIR-}}\"\n"
        );
        if name != ".zlogout" {
            content.push_str(&restore_path);
            content.push_str(&format!(
                "export ZDOTDIR={}\n",
                shell_quote(&text(&shell_home))
            ));
            content.push_str(&restore_bash);
        }
        write_asset(&shell_home.join(name), content.as_bytes(), 0o400)?;
    }
    Ok(BTreeMap::from([
        ("BASH_ENV".into(), text(&bash_env)),
        ("ZDOTDIR".into(), text(&shell_home)),
        (
            "GOBBY_CARGO_ORIGINAL_BASH_ENV".into(),
            original_bash.to_owned(),
        ),
        (
            "GOBBY_CARGO_ORIGINAL_ZDOTDIR".into(),
            original_zsh.to_owned(),
        ),
    ]))
}

#[cfg(test)]
#[path = "cargo/tests.rs"]
mod tests;
