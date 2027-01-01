//! Acquire and publish the pinned SRT runtime under the shared install lock.

mod patch;
mod toolchain;

use anyhow::{Context, Result, bail, ensure};
use gobby_core::child::{
    CancelSignal, Capture, ChildSpec, Cleanup, EnvPolicy, LeaderExit, ProviderEnvironment,
    RunOutcome, RunSpec, run, run_blocking,
};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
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

pub(crate) fn install_srt(home: &Path) -> Result<(), SandboxError> {
    let root = install_root(home);
    let parent = root
        .parent()
        .ok_or_else(|| lockout("managed SRT install root is invalid"))?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .map_err(|error| lockout(format!("create managed SRT install directory: {error}")))?;
    with_install_lock(&root, || {
        install_locked(&root).map_err(|error| lockout(format!("{error:#}")))
    })
}

fn install_locked(root: &Path) -> Result<()> {
    let previous = root.with_file_name(format!(".{}.previous", SRT_RELEASE.version));
    let search = std::env::var_os("PATH").unwrap_or_else(|| toolchain::DEFAULT_PATH.into());
    let mut checked = HashSet::new();
    let node = toolchain::find_tool(&search, "node")
        .context("Node.js is required to install Gobby's managed SRT runtime")?;
    toolchain::warn_if_shared(&node, &mut checked);
    let node = fs::canonicalize(&node).context("resolve the Node.js executable")?;
    let verified = fs::symlink_metadata(root).is_ok_and(|metadata| metadata.is_dir())
        && verify_tree(root).is_ok();
    if verified {
        probe_node(&node)?;
        return remove_tree(&previous).context("clean the previous managed SRT installation");
    }
    if matches!(
        restage_runner(root, || probe_node(&node))?,
        RunnerRestage::Restaged
    ) {
        verify_tree(root)?;
        return remove_tree(&previous).context("clean the previous managed SRT installation");
    }

    let npm = toolchain::find_tool(&search, "npm")
        .context("npm is required to install Gobby's managed SRT runtime")?;
    toolchain::warn_if_shared(&npm, &mut checked);
    let npm = fs::canonicalize(&npm).context("resolve the npm executable")?;
    probe_node(&node)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    stage_and_promote(root, &previous, &node, |staging| {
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
    root: &Path,
    previous: &Path,
    node: &Path,
    acquire: impl FnOnce(&Path) -> Result<()>,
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
    let staging = tempfile::Builder::new()
        .prefix(&format!(".{}-", SRT_RELEASE.version))
        .tempdir_in(parent)?
        .keep();
    let result = stage_package_inputs(&staging)
        .and_then(|()| acquire(&staging))
        .and_then(|()| finish_staging(&staging, node))
        .and_then(|()| promote(&staging, root, previous));
    let cleanup = remove_tree(&staging).context("clean managed SRT staging directory");
    result.and(cleanup)
}

fn stage_package_inputs(staging: &Path) -> Result<()> {
    fs::write(staging.join("package-lock.json"), LOCKFILE)?;
    fs::write(
        staging.join("package.json"),
        serde_json::to_vec(&json!({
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

fn promote(staging: &Path, root: &Path, previous: &Path) -> Result<()> {
    match fs::symlink_metadata(root) {
        Ok(_) => {
            remove_tree(previous)?;
            rename_install(root, previous)
                .context("move the old managed SRT installation aside")?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("inspect the existing managed SRT installation"),
    }
    if let Err(error) = rename_install(staging, root) {
        restore_previous(previous, root).with_context(|| {
            format!("restore the previous managed SRT installation after promotion failed: {error}")
        })?;
        return Err(error).context("publish the staged managed SRT installation");
    }
    remove_tree(previous).context("clean the previous managed SRT installation")
}

fn restore_previous(previous: &Path, root: &Path) -> io::Result<()> {
    match fs::symlink_metadata(previous) {
        Ok(_) => match rename_install(previous, root) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            result => result,
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(any(target_vendor = "apple", target_os = "android", target_os = "linux"))]
fn rename_install(source: &Path, destination: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};

    renameat_with(CWD, source, CWD, destination, RenameFlags::NOREPLACE).map_err(io::Error::from)
}

#[cfg(not(any(target_vendor = "apple", target_os = "android", target_os = "linux")))]
fn rename_install(_source: &Path, _destination: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "atomic managed SRT publication is unavailable on this platform",
    ))
}

fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(info) if info.is_dir() => {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            for child in walk(path) {
                if fs::symlink_metadata(&child)?.is_dir() {
                    fs::set_permissions(child, fs::Permissions::from_mode(0o700))?;
                }
            }
            fs::remove_dir_all(path)
        }
        Ok(_) => fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

async fn acquire_package(staging: &Path, npm: &Path) -> Result<()> {
    fs::write(staging.join(TARBALL), download_tarball().await?)?;
    run_npm(staging, npm, std::env::vars_os().collect()).await
}

/// Run npm with the operator's whole `environment`, as Python does. `NODE_OPTIONS`, `NODE_PATH`
/// and npm's own settings in it take effect.
async fn run_npm(staging: &Path, npm: &Path, environment: ProviderEnvironment) -> Result<()> {
    let child = ChildSpec::new(npm, staging)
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
    };
    match run(
        spec,
        Instant::now() + Duration::from_secs(180),
        CancelSignal::new(),
    )
    .await
    {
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
