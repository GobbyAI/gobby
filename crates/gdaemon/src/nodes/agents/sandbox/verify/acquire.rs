//! Acquire and publish the pinned SRT runtime under the shared install lock.

mod patch;
mod toolchain;
mod trust;

use anyhow::{Context, Result, bail, ensure};
use gobby_core::child::{
    CancelSignal, Capture, ChildSpec, Cleanup, EnvPolicy, LeaderExit, ProviderEnvironment,
    RunOutcome, RunSpec, run, run_blocking,
};
use gobby_core::held_directory;
use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, chmodat, fchmod, fstat, mkdirat, openat, statat, unlinkat,
};
use rustix::io::Errno;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{
    BUNDLED_RUNNER, CONTENT_MANIFEST_NAME, NODE_PROBE_TIMEOUT, NODE_VERSION_OUTPUT_LIMIT,
    SRT_RELEASE, SandboxError, build_srt_content_manifest, install_root, lockout, receipt_fields,
    require_supported_node_version,
    restage::{RunnerRestage, restage_runner},
    sha256_hex, verify_tree, walk, with_install_lock,
};

const LOCKFILE: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../src/gobby/install/srt-package-lock.json"
));
const TARBALL: &str = "sandbox-runtime.tgz";
const MAX_TARBALL_BYTES: usize = 16 * 1024 * 1024;
const MAX_TARBALL_REQUESTS: usize = 8;

/// An npm process may still be using the staging tree, so nothing may delete it.
#[derive(Debug, thiserror::Error)]
#[error("npm process cleanup could not be confirmed")]
struct NpmCleanupUnconfirmed;

pub(crate) fn install_srt(home: &Path) -> Result<(), SandboxError> {
    let root = install_root(home);
    let parent = root
        .parent()
        .ok_or_else(|| lockout("managed SRT install root is invalid"))?;
    let held =
        trust::admit_install_parent(parent).map_err(|error| lockout(format!("{error:#}")))?;
    with_install_lock(&root, || {
        let search = std::env::var_os("PATH").unwrap_or_else(|| toolchain::DEFAULT_PATH.into());
        install_locked(&held, &root, &search).map_err(|error| lockout(format!("{error:#}")))
    })
}

/// Fail unless `held`, the admitted install directory, is still the one that contains `root`.
fn require_held(held: &File, root: &Path) -> Result<(), SandboxError> {
    if root
        .parent()
        .is_some_and(|parent| held_directory::still_names(parent, held))
    {
        return Ok(());
    }
    Err(lockout("managed SRT install directory changed"))
}

fn install_locked(held: &File, root: &Path, search: &OsStr) -> Result<()> {
    require_held(held, root)?;
    let probe = |node: &Path| {
        probe_node(node)?;
        require_held(held, root)
    };
    let previous = root.with_file_name(format!(".{}.previous", SRT_RELEASE.version));
    let interrupted = held_entry(held, root)
        .context("inspect the existing managed SRT installation")?
        .is_none();
    if interrupted
        && held_entry(held, &previous).context("inspect the previous managed SRT installation")?
            == Some(FileType::Directory)
        && verify_tree(&previous).is_ok()
    {
        require_held(held, root)?;
        restore_previous(held, &previous, root)
            .context("restore the managed SRT installation after an interrupted promotion")?;
    }
    let mut checked = HashSet::new();
    let node = toolchain::find_tool(search, "node")
        .context("Node.js is required to install Gobby's managed SRT runtime")?;
    toolchain::warn_if_shared(&node, &mut checked);
    let node = fs::canonicalize(&node).context("resolve the Node.js executable")?;
    let verified = fs::symlink_metadata(root).is_ok_and(|metadata| metadata.is_dir())
        && verify_tree(root).is_ok();
    if verified {
        probe(&node)?;
        return remove_tree(held, &previous).context("clean the previous managed SRT installation");
    }
    if matches!(
        restage_runner(root, || probe(&node))?,
        RunnerRestage::Restaged
    ) {
        verify_tree(root)?;
        require_held(held, root)?;
        return remove_tree(held, &previous).context("clean the previous managed SRT installation");
    }

    let npm = toolchain::find_tool(search, "npm")
        .context("npm is required to install Gobby's managed SRT runtime")?;
    toolchain::warn_if_shared(&npm, &mut checked);
    let npm = fs::canonicalize(&npm).context("resolve the npm executable")?;
    probe(&node)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    stage_and_promote(held, root, &previous, &node, |staging| {
        runtime.block_on(acquire_package(staging, &npm))
    })
}

fn probe_node(node: &Path) -> Result<(), SandboxError> {
    let spec = RunSpec {
        // The environment npm gets, so a version-manager shim selects the same Node.
        child: ChildSpec::new(node, "/").args(["--version"]).env(
            std::env::vars_os().collect(),
            EnvPolicy::Inherit {
                remove: &[],
                overlay: ProviderEnvironment::new(),
            },
        ),
        stdin: None,
        stdout: Capture::Head(NODE_VERSION_OUTPUT_LIMIT),
        stderr: Capture::Head(0),
        leader_exit: LeaderExit::AwaitEof,
    };
    match run_blocking(spec, Instant::now() + NODE_PROBE_TIMEOUT) {
        RunOutcome::Exited {
            code: 0,
            capture,
            cleanup: Cleanup::Confirmed,
        } if capture.io.is_none() && capture.stdout_total <= NODE_VERSION_OUTPUT_LIMIT as u64 => {
            require_supported_node_version(&capture.stdout)
        }
        RunOutcome::TimedOut { .. } => Err(lockout("Node.js version check timed out")),
        _ => Err(lockout("Node.js version could not be verified")),
    }
}

fn stage_and_promote(
    held: &File,
    root: &Path,
    previous: &Path,
    node: &Path,
    acquire: impl FnOnce(&Staging) -> Result<()>,
) -> Result<()> {
    ensure!(
        sha256_hex(LOCKFILE) == SRT_RELEASE.lockfile_sha256,
        "bundled SRT lockfile checksum mismatch"
    );
    ensure!(
        sha256_hex(BUNDLED_RUNNER) == SRT_RELEASE.runner_sha256,
        "bundled SRT runner checksum mismatch"
    );
    let parent = root
        .parent()
        .context("managed SRT install root is invalid")?;
    require_held(held, root)?;
    let staging = Staging::create(held, parent)?;
    let result = stage_package_inputs(&staging.directory)
        .and_then(|()| Ok(require_held(held, root)?))
        .and_then(|()| acquire(&staging))
        .and_then(|()| Ok(require_held(held, root)?))
        .and_then(|()| staging.require_at(held, &staging.path))
        .and_then(|()| finish_staging(&staging.path, node))
        .and_then(|()| Ok(require_held(held, root)?))
        .and_then(|()| promote(held, &staging, root, previous));
    if let Err(error) = &result
        && error.is::<NpmCleanupUnconfirmed>()
    {
        return result
            .with_context(|| format!("kept managed SRT staging at {}", staging.path.display()));
    }
    let cleanup = staging
        .remove(held)
        .context("clean managed SRT staging directory");
    result.and(cleanup)?;
    Ok(require_held(held, root)?)
}

/// A new directory inside the held install directory, with its own held descriptor.
struct Staging {
    path: PathBuf,
    directory: Arc<File>,
}

impl Staging {
    fn create(held: &File, parent: &Path) -> io::Result<Self> {
        let (directory, path) = tempfile::Builder::new()
            .prefix(&format!(".{}-", SRT_RELEASE.version))
            .disable_cleanup(true)
            .make_in(parent, |path| {
                create_directory(held, path.file_name().ok_or(io::ErrorKind::InvalidInput)?)
            })?
            .into_parts();
        Ok(Self {
            path: path.to_path_buf(),
            directory: Arc::new(directory),
        })
    }

    /// Whether `path`'s file name in the held install directory is still this directory.
    fn is_at(&self, held: &File, path: &Path) -> io::Result<bool> {
        let own = fstat(&self.directory)?;
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        match statat(held, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(named) => Ok((own.st_dev, own.st_ino) == (named.st_dev, named.st_ino)),
            Err(Errno::NOENT) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Delete this directory. Only the held directory is emptied. Another one that takes its name
    /// after the check stays, unless it is empty.
    fn remove(&self, held: &File) -> io::Result<()> {
        if !self.is_at(held, &self.path)? {
            return Ok(());
        }
        empty_directory(&self.directory)?;
        let name = self.path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        Ok(unlinkat(held, name, AtFlags::REMOVEDIR)?)
    }

    fn require_at(&self, held: &File, path: &Path) -> Result<()> {
        ensure!(
            self.is_at(held, path)
                .context("inspect the managed SRT staging directory")?,
            "managed SRT staging directory changed at {}",
            path.display()
        );
        Ok(())
    }
}

fn create_directory(parent: &File, name: &OsStr) -> io::Result<File> {
    mkdirat(parent, name, Mode::RWXU)?;
    Ok(open_directory(parent, name)?.into())
}

fn open_directory(parent: impl AsFd, name: &OsStr) -> rustix::io::Result<OwnedFd> {
    openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// Write a file that must not exist yet in an open directory.
fn write_new(directory: &File, name: &str, content: &[u8]) -> io::Result<()> {
    let file = openat(
        directory,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?;
    File::from(file).write_all(content)
}

fn stage_package_inputs(staging: &File) -> Result<()> {
    write_new(staging, "package-lock.json", LOCKFILE)?;
    write_new(
        staging,
        "package.json",
        &serde_json::to_vec(&json!({
            "name": "gobby-managed-srt",
            "version": "0.0.0",
            "private": true,
            "dependencies": {(SRT_RELEASE.package): format!("file:{TARBALL}")},
        }))?,
    )?;
    Ok(())
}

fn finish_staging(staging: &Path, node: &Path) -> Result<()> {
    patch::apply(staging)?;
    let runner = staging.join("runner.mjs");
    fs::write(&runner, BUNDLED_RUNNER)?;
    fs::set_permissions(&runner, fs::Permissions::from_mode(0o700))?;
    let mut receipt: serde_json::Map<String, Value> = receipt_fields()
        .into_iter()
        .map(|(key, value)| (key.into(), Value::String(value.into())))
        .collect();
    receipt.insert("node".into(), json!(node));
    fs::write(staging.join("receipt.json"), serde_json::to_vec(&receipt)?)?;
    fs::write(
        staging.join(CONTENT_MANIFEST_NAME),
        serde_json::to_vec(&build_srt_content_manifest(staging))?,
    )?;
    for path in walk(staging).into_iter().rev().chain([staging.to_owned()]) {
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.is_symlink() {
            continue;
        }
        let executable = metadata.is_dir()
            || metadata.permissions().mode() & 0o111 != 0
            || path.file_name().is_some_and(|name| name == "apply-seccomp");
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(if executable { 0o555 } else { 0o444 }),
        )?;
    }
    verify_tree(staging)?;
    Ok(())
}

fn promote(held: &File, staging: &Staging, root: &Path, previous: &Path) -> Result<()> {
    let existing =
        held_entry(held, root).context("inspect the existing managed SRT installation")?;
    if existing.is_some() {
        remove_tree(held, previous)?;
        rename_install(held, root, previous)
            .context("move the old managed SRT installation aside")?;
    }
    if let Err(error) = publish(held, staging, root) {
        restore_previous(held, previous, root).with_context(|| {
            format!(
                "restore the previous managed SRT installation after promotion failed: {error:#}"
            )
        })?;
        return Err(error).context("publish the staged managed SRT installation");
    }
    remove_tree(held, previous).context("clean the previous managed SRT installation")
}

fn publish(held: &File, staging: &Staging, root: &Path) -> Result<()> {
    staging.require_at(held, &staging.path)?;
    rename_install(held, &staging.path, root)?;
    confirm_published(held, staging, root)
}

/// Fail unless the verified staging directory is what got published. Anything else is moved back
/// to the staging name, so the previous installation can return.
fn confirm_published(held: &File, staging: &Staging, root: &Path) -> Result<()> {
    let confirmed = staging.require_at(held, root);
    if confirmed.is_err() && held_entry(held, root)?.is_some() {
        rename_install(held, root, &staging.path)
            .context("withdraw an unverified managed SRT installation")?;
    }
    confirmed
}

fn restore_previous(held: &File, previous: &Path, root: &Path) -> io::Result<()> {
    if held_entry(held, previous)?.is_none() {
        return Ok(());
    }
    match rename_install(held, previous, root) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

/// Type of the entry with `path`'s file name in the held install directory, if there is one.
fn held_entry(held: &File, path: &Path) -> io::Result<Option<FileType>> {
    entry_type(held, path.file_name().ok_or(io::ErrorKind::InvalidInput)?)
}

fn entry_type(directory: impl AsFd, name: &OsStr) -> io::Result<Option<FileType>> {
    match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(FileType::from_raw_mode(stat.st_mode))),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Rename inside the held install directory, whatever its path names by now.
#[cfg(any(target_vendor = "apple", target_os = "android", target_os = "linux"))]
fn rename_install(held: &File, source: &Path, destination: &Path) -> io::Result<()> {
    use rustix::fs::{RenameFlags, renameat_with};

    let source = source.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let destination = destination.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    renameat_with(held, source, held, destination, RenameFlags::NOREPLACE).map_err(io::Error::from)
}

#[cfg(not(any(target_vendor = "apple", target_os = "android", target_os = "linux")))]
fn rename_install(_held: &File, _source: &Path, _destination: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "atomic managed SRT publication is unavailable on this platform",
    ))
}

/// Remove `path`'s file name from the held install directory, whatever its path names by now.
fn remove_tree(held: &File, path: &Path) -> io::Result<()> {
    remove_entry(held, path.file_name().ok_or(io::ErrorKind::InvalidInput)?)
}

fn remove_entry(parent: impl AsFd, name: &OsStr) -> io::Result<()> {
    let parent = parent.as_fd();
    match entry_type(parent, name)? {
        None => return Ok(()),
        Some(FileType::Directory) => {}
        Some(_) => return Ok(unlinkat(parent, name, AtFlags::empty())?),
    }
    let directory = match open_directory(parent, name) {
        // Linux has no such chmod without following links, so there this stays an error.
        Err(Errno::ACCESS) => {
            chmodat(parent, name, Mode::RWXU, AtFlags::SYMLINK_NOFOLLOW)?;
            open_directory(parent, name)?
        }
        opened => opened?,
    };
    empty_directory(&directory)?;
    Ok(unlinkat(parent, name, AtFlags::REMOVEDIR)?)
}

fn empty_directory(directory: impl AsFd) -> io::Result<()> {
    let directory = directory.as_fd();
    fchmod(directory, Mode::RWXU)?;
    // Read every name first: removing entries while reading can skip some.
    let entries = Dir::read_from(directory)?.collect::<Result<Vec<_>, _>>()?;
    for entry in entries {
        let child = OsStr::from_bytes(entry.file_name().to_bytes());
        if child != "." && child != ".." {
            remove_entry(directory, child)?;
        }
    }
    Ok(())
}

async fn acquire_package(staging: &Staging, npm: &Path) -> Result<()> {
    write_new(&staging.directory, TARBALL, &download_tarball().await?)?;
    run_npm(staging, npm, std::env::vars_os().collect()).await
}

/// Run npm with the operator's whole `environment`, as Python does. `NODE_OPTIONS`, `NODE_PATH`
/// and npm's own settings in it take effect.
async fn run_npm(staging: &Staging, npm: &Path, environment: ProviderEnvironment) -> Result<()> {
    let child = ChildSpec::new(npm, &staging.path)
        .args([
            "ci",
            "--ignore-scripts",
            "--no-audit",
            "--no-fund",
            "--omit=dev",
        ])
        .env(
            environment,
            EnvPolicy::Inherit {
                remove: &[],
                overlay: ProviderEnvironment::new(),
            },
        );
    let spec = RunSpec {
        child,
        stdin: None,
        stdout: Capture::Head(0),
        stderr: Capture::Head(0),
        leader_exit: LeaderExit::AwaitEof,
    }
    .with_working_directory(Arc::clone(&staging.directory));
    let outcome = run(
        spec,
        Instant::now() + Duration::from_secs(180),
        CancelSignal::new(),
    )
    .await;
    require_npm_success(outcome)
}

fn require_npm_success(outcome: RunOutcome) -> Result<()> {
    if let RunOutcome::Exited { cleanup, .. }
    | RunOutcome::Signaled { cleanup, .. }
    | RunOutcome::TimedOut { cleanup, .. }
    | RunOutcome::Cancelled { cleanup, .. }
    | RunOutcome::StageUnmet { cleanup, .. } = &outcome
        && *cleanup != Cleanup::Confirmed
    {
        return Err(NpmCleanupUnconfirmed.into());
    }
    match outcome {
        RunOutcome::Exited {
            code: 0,
            capture,
            cleanup: Cleanup::Confirmed,
        } if capture.io.is_none() => Ok(()),
        RunOutcome::TimedOut { .. } => bail!("npm timed out installing managed SRT"),
        RunOutcome::Exited { code, .. } if code != 0 => {
            bail!("npm failed to install managed SRT (exit code {code})")
        }
        _ => bail!("npm did not complete a managed SRT installation"),
    }
}

async fn download_tarball() -> Result<Vec<u8>> {
    let url = reqwest::Url::parse(SRT_RELEASE.tarball_url)?;
    ensure!(
        url.scheme() == "https",
        "managed SRT tarball URL must use HTTPS"
    );
    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .user_agent(format!("gobby-srt/{}", SRT_RELEASE.version))
        .build()?;
    for _ in 0..MAX_TARBALL_REQUESTS {
        let mut response = client.get(url.clone()).send().await?.error_for_status()?;
        ensure!(
            response.status().is_success(),
            "managed SRT download returned {}",
            response.status()
        );
        let expected = response.content_length();
        ensure!(
            expected.is_none_or(|length| length <= MAX_TARBALL_BYTES as u64),
            "SRT tarball exceeded the expected size limit"
        );
        let mut bytes = Vec::with_capacity(expected.unwrap_or_default() as usize);
        let complete = loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    ensure!(
                        chunk.len() <= MAX_TARBALL_BYTES - bytes.len(),
                        "SRT tarball exceeded the expected size limit"
                    );
                    bytes.extend_from_slice(&chunk);
                }
                Ok(None) => break expected.is_none_or(|length| length == bytes.len() as u64),
                Err(_) => break false,
            }
        };
        if complete && sha256_hex(&bytes) == SRT_RELEASE.tarball_sha256 {
            return Ok(bytes);
        }
    }
    bail!("SRT tarball checksum mismatch after {MAX_TARBALL_REQUESTS} attempts")
}

#[cfg(test)]
mod tests;
