//! Native process checks before managed-binary promotion.

use std::fs;
#[cfg(any(target_os = "macos", test))]
use std::fs::{DirBuilder, OpenOptions};
#[cfg(any(target_os = "macos", test))]
use std::io;
use std::path::Path;
#[cfg(any(target_os = "macos", test))]
use std::path::PathBuf;
use std::process::Command;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use regex::Regex;

use crate::installed_set::{OUTPUT_LIMIT, capture_probe};

use super::super::generations::promotion_refusal;
use super::{ReleaseCandidate, ReleaseIdentity, check_reported_release, require_managed_binary};

#[cfg(test)]
mod tests;

/// Inputs for read-only release admission before staging.
pub struct AdmissionRequest<'a> {
    pub name: &'a str,
    pub candidate: &'a Path,
    pub bin_dir: &'a Path,
    pub workspace: bool,
    pub source_identity: Option<&'a str>,
    pub hold_token: Option<&'a str>,
    pub now: SystemTime,
}

/// Check the reported version, promotion hold and release identity.
pub fn admit_binary_release(request: AdmissionRequest<'_>) -> Result<ReleaseIdentity, String> {
    admit_with(request, probe_native_version, same_legacy_executable)
}

/// Admit a candidate from a workspace, deriving source identity when unspecified.
pub fn admit_workspace_binary_release(
    root: &Path,
    request: AdmissionRequest<'_>,
) -> Result<ReleaseIdentity, String> {
    admit_with_root(
        request,
        Some(root),
        probe_native_version,
        same_legacy_executable,
    )
}

/// [`probe_native_version`]'s bound.
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// [`probe_native_version`]'s bound in unit tests. Their fixtures are freshly written scripts, and
/// macOS can stall a new executable's first exec for minutes while syspolicyd assesses it. The
/// tests that prove the bound itself call [`probe_native_version_within`] with their own.
#[cfg(test)]
const TEST_VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(180);

/// Read the reported numeric version with a bounded native process probe.
pub fn probe_native_version(binary: &Path) -> Option<String> {
    #[cfg(not(test))]
    let timeout = VERSION_PROBE_TIMEOUT;
    #[cfg(test)]
    let timeout = TEST_VERSION_PROBE_TIMEOUT;
    probe_native_version_within(binary, timeout)
}

fn probe_native_version_within(binary: &Path, timeout: Duration) -> Option<String> {
    static VERSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\bv?(\d+(?:\.\d+){1,3})(?:[-+][^\s]+)?\b")
            .expect("valid native version pattern")
    });

    let binary = fs::canonicalize(binary).ok()?;
    if !binary.is_file() {
        return None;
    }
    let mut command = Command::new(binary);
    command.arg("--version");
    let output = capture_probe(command, timeout).ok()?;
    // A full buffer could be truncated in the middle of a reported version.
    if !output.status.success()
        || output.stdout.len() >= OUTPUT_LIMIT
        || output.stderr.len() >= OUTPUT_LIMIT
    {
        return None;
    }
    let stdout = std::str::from_utf8(&output.stdout).ok()?.trim();
    let stderr = std::str::from_utf8(&output.stderr).ok()?.trim();
    let version = VERSION.captures(if stdout.is_empty() { stderr } else { stdout })?;
    Some(version.get(1)?.as_str().to_owned())
}

fn admit_with(
    request: AdmissionRequest<'_>,
    probe: impl Fn(&Path) -> Option<String>,
    same_legacy: impl FnOnce(&Path, &Path) -> bool,
) -> Result<ReleaseIdentity, String> {
    admit_with_root(request, None, probe, same_legacy)
}

fn admit_with_root(
    request: AdmissionRequest<'_>,
    workspace_root: Option<&Path>,
    probe: impl Fn(&Path) -> Option<String>,
    same_legacy: impl FnOnce(&Path, &Path) -> bool,
) -> Result<ReleaseIdentity, String> {
    let AdmissionRequest {
        name,
        candidate,
        bin_dir,
        workspace,
        source_identity,
        hold_token,
        now,
    } = request;
    require_managed_binary(name).map_err(|error| error.to_string())?;
    let version = probe(candidate)
        .ok_or_else(|| format!("{name}: candidate did not report a version; rebuild it"))?;
    if let Some(refusal) = promotion_refusal(bin_dir, name, Some(&version), hold_token, now) {
        return Err(format!("{name}: {refusal}"));
    }
    check_reported_release(
        ReleaseCandidate {
            name,
            candidate,
            bin_dir,
            workspace,
            workspace_root,
            source_identity,
        },
        version,
        probe,
        same_legacy,
    )
}

#[cfg(target_os = "macos")]
pub(super) fn same_legacy_executable(candidate: &Path, installed: &Path) -> bool {
    same_legacy_executable_with(&std::env::temp_dir(), candidate, installed, |invocation| {
        let mut command = Command::new(invocation.get_program());
        command.args(invocation.get_args());
        capture_probe(command, Duration::from_secs(30)).is_ok_and(|output| output.status.success())
    })
}

#[cfg(not(target_os = "macos"))]
pub(super) fn same_legacy_executable(_: &Path, _: &Path) -> bool {
    false
}

#[cfg(any(target_os = "macos", test))]
fn same_legacy_executable_with(
    scratch_parent: &Path,
    candidate: &Path,
    installed: &Path,
    mut run: impl FnMut(&Command) -> bool,
) -> bool {
    let mut compare = || -> io::Result<bool> {
        let scratch = ComparisonScratch::create(scratch_parent)?;
        let copies = [scratch.0.join("candidate"), scratch.0.join("installed")];
        for (original, copy) in [candidate, installed].into_iter().zip(&copies) {
            copy_for_comparison(original, copy)?;
            // Signing can adjust Mach-O load commands as well as the signature blob.
            // Normalize both files with the same identifier before stripping the signature.
            let mut sign = Command::new("/usr/bin/codesign");
            sign.args(["-f", "-s", "-", "-i", "gobby-release-comparison"])
                .arg(copy);
            let mut strip = Command::new("/usr/bin/codesign");
            strip.arg("--remove-signature").arg(copy);
            if !run(&sign) || !run(&strip) {
                return Ok(false);
            }
        }
        Ok(fs::read(&copies[0])? == fs::read(&copies[1])?)
    };
    compare().unwrap_or(false)
}

#[cfg(any(target_os = "macos", test))]
fn copy_for_comparison(source: &Path, destination: &Path) -> io::Result<()> {
    let source = fs::canonicalize(source)?;
    if !source.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut input = OpenOptions::new();
    let mut output = OpenOptions::new();
    input.read(true);
    output.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        input.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        output.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut input = input.open(source)?;
    if !input.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    io::copy(&mut input, &mut output.open(destination)?)?;
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
struct ComparisonScratch(PathBuf);

#[cfg(any(target_os = "macos", test))]
impl ComparisonScratch {
    fn create(parent: &Path) -> io::Result<Self> {
        let parent = std::path::absolute(parent)?;
        let path = parent.join(format!(
            ".gobby-release-identity-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path)?;
        Ok(Self(path))
    }
}

#[cfg(any(target_os = "macos", test))]
impl Drop for ComparisonScratch {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(error_kind = ?error.kind(), "could not clean up release comparison scratch directory");
        }
    }
}
