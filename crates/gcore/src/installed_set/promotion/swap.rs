//! Dormant swap and settlement for staged workspace binaries.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::bundle::NODE_BUNDLE_MEMBERS;
use super::generations::{GenerationLock, promotion_refusal};
use super::release::native::probe_native_version;
use super::release::{
    ReleaseIdentity, file_digest, open_regular, recheck_component_release, write_release_identity,
};
use super::require_installed_agreement;
use super::stage::{COMPANION_MEMBERS, StagedCandidate, StagingDirectory, verify_signed_digest};
use super::stamps::write_stamp;
use super::trust::trusted_bin_dir;
use crate::installed_set::{Identity, SET_MEMBERS, native_bin_name};
use crate::pid_file::platform::open_regular_read;
use crate::version_pins::MANAGED_BIN_VERSION_PINS;

#[cfg(test)]
mod tests;

/// A staged workspace member with its original artifact receipt and source commit.
pub struct SwapMember<'a> {
    pub staged: &'a StagedCandidate,
    pub receipt: Option<&'a ReleaseIdentity>,
    pub source_commit: Option<&'a str>,
}

/// The staged members must belong to this bin directory.
pub struct SwapRequest<'a> {
    pub bin_dir: &'a Path,
    pub members: &'a [SwapMember<'a>],
    pub hold_token: Option<&'a str>,
}

/// A companion staged directly beneath its destination bin directory.
pub struct ComponentSwapRequest<'a> {
    pub bin_dir: &'a Path,
    pub staged: &'a StagedCandidate,
    pub hold_token: Option<&'a str>,
    pub source_commit: Option<&'a str>,
}

const CLIENT_ALIAS: &str = "gobby";
const CLIENT_ALIAS_SOURCE: &str = ".gobby-source-sha256";
/// A hex SHA-256 digest and its line ending, `\r\n` at most.
const CLIENT_ALIAS_SOURCE_BYTES: u64 = 66;

fn client_alias_source(bin_dir: &Path) -> io::Result<Option<String>> {
    let stamp_error =
        |error: io::Error| io::Error::new(error.kind(), format!("{CLIENT_ALIAS_SOURCE}: {error}"));
    // The naming cutover writes this stamp when it first publishes the alias.
    let path = bin_dir.join(CLIENT_ALIAS_SOURCE);
    let file = match open_regular_read(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(stamp_error(error)),
    };
    // Judge the opened file, so a replaced path cannot change what is read.
    require_owner_controlled(&file.metadata()?, false, 0o022).map_err(stamp_error)?;
    let mut contents = String::new();
    file.take(CLIENT_ALIAS_SOURCE_BYTES + 1)
        .read_to_string(&mut contents)
        .map_err(stamp_error)?;
    let digest = contents.trim();
    if contents.len() as u64 > CLIENT_ALIAS_SOURCE_BYTES
        || digest.len() != 64
        || !digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{CLIENT_ALIAS_SOURCE}: expected a SHA-256 digest"),
        ));
    }
    Ok(Some(digest.to_owned()))
}

/// Before the naming cutover only `gclient` is required. Afterward the alias
/// must have the expected source stamp and match the installed signed executable.
pub fn client_alias_matches_source(bin_dir: &Path, artifact_sha256: &str) -> bool {
    // Route invalid installations through the existing promotion path for a diagnostic.
    check_client_alias_source(bin_dir, artifact_sha256).unwrap_or(false)
}

fn check_client_alias_source(bin_dir: &Path, artifact_sha256: &str) -> io::Result<bool> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    let bin_dir = trusted_bin_dir(bin_dir)?;
    let _lock = GenerationLock::acquire(&bin_dir)?;
    let Some(digest) = client_alias_source(&bin_dir)? else {
        return Ok(true);
    };
    if digest != artifact_sha256 {
        return Ok(false);
    }

    let alias = bin_dir.join(native_bin_name(CLIENT_ALIAS));
    let client = bin_dir.join(native_bin_name("gclient"));
    for path in [&alias, &client] {
        let metadata = fs::symlink_metadata(path)?;
        require_owner_controlled(&metadata, false, 0o022)?;
        #[cfg(unix)]
        if metadata.mode() & 0o100 == 0 {
            return Ok(false);
        }
    }
    Ok(file_digest(&alias)? == file_digest(&client)?)
}

/// Promote one companion and settle its source-hash and version under the generation lock.
pub fn swap_staged_component(request: ComponentSwapRequest<'_>) -> SwapReport {
    swap_component_with(request, super::release::native::probe_native_version)
}

fn swap_component_with(
    request: ComponentSwapRequest<'_>,
    probe_version: impl Fn(&Path) -> Option<String>,
) -> SwapReport {
    swap_component_locked(request, probe_version, true, || Ok(()))
        .unwrap_or_else(SwapReport::preparation_failed)
}

/// Promote one companion like `swap_staged_component`, then run `settle` under the same lock
/// once its stamps are written. A `settle` failure is a settlement failure: the new binary stays
/// installed and the promotion is still recorded.
pub(super) fn swap_component_settled(
    request: ComponentSwapRequest<'_>,
    probe_version: impl Fn(&Path) -> Option<String>,
    settle: impl FnOnce() -> io::Result<()>,
) -> SwapReport {
    // Restore settles the alias from its selected generation.
    swap_component_locked(request, probe_version, false, settle)
        .unwrap_or_else(SwapReport::preparation_failed)
}

fn swap_component_locked(
    request: ComponentSwapRequest<'_>,
    probe_version: impl Fn(&Path) -> Option<String>,
    refresh_client_alias: bool,
    settle: impl FnOnce() -> io::Result<()>,
) -> io::Result<SwapReport> {
    let bin_dir = trusted_bin_dir(request.bin_dir)?;
    let lock = GenerationLock::acquire(&bin_dir)?;
    let staged = request.staged;
    let name = staged.member;
    if !COMPANION_MEMBERS.contains(&name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "provide a staged companion",
        ));
    }
    let receipt = staged.component_release()?;
    let directory = staged
        .path()
        .parent()
        .ok_or_else(|| io::Error::other("staged member has no private directory"))?;
    let stage_dir = directory.canonicalize()?;
    let source = stage_dir.join(native_bin_name(name));
    if stage_dir.parent() != Some(bin_dir.as_path()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "companion is staged outside the target bin directory",
        ));
    }

    check_component_stage(&bin_dir, directory, &source, staged)?;
    admit(&bin_dir, staged, request.hold_token)?;
    require_trusted_release_inputs(&bin_dir, name)?;
    let receipt = recheck_component_release(name, &source, &bin_dir, receipt, probe_version)
        .map_err(|error| io::Error::new(io::ErrorKind::PermissionDenied, error))?;
    check_component_stage(&bin_dir, directory, &source, staged)?;
    let refresh_alias =
        refresh_client_alias && name == "gclient" && client_alias_source(&bin_dir)?.is_some();
    let mut progress = PromotionProgress::retain_with_lock(lock, &[name], 1)?;

    let mut report = SwapReport::default();
    if let Err(cause) = replace_binary(&bin_dir, name, &source, |from, to| {
        check_component_stage(&bin_dir, directory, from, staged)?;
        fs::rename(from, to)
    }) {
        report.failure = Some(SwapFailure::Swap {
            member: name,
            cause,
        });
        return Ok(report);
    }
    progress.promoted.push(name);
    progress.source_commits.push((name, request.source_commit));
    if let Err(error) = write_release_identity(&bin_dir, name, &receipt) {
        report.warnings.push(format!(
            "{name}: could not write new release receipt: {error}"
        ));
    }
    let source_stamp = format!("{}\n", staged.artifact_sha256);
    let settled = write_stamp(
        &bin_dir,
        &format!(".{name}-source-sha256"),
        source_stamp.as_bytes(),
    )
    .and_then(|()| {
        write_stamp(
            &bin_dir,
            &format!(".{name}-version"),
            format!("{}\n", staged.version).as_bytes(),
        )
    })
    .and_then(|()| {
        if refresh_alias {
            install_binary_link(&bin_dir, CLIENT_ALIAS, &source, |from, to| {
                check_component_stage(&bin_dir, directory, from, staged)?;
                fs::rename(from, to)
            })?;
            write_stamp(&bin_dir, CLIENT_ALIAS_SOURCE, source_stamp.as_bytes())?;
        }
        settle()
    });
    if let Err(cause) = settled {
        report.failure = Some(SwapFailure::Settlement {
            unsettled: vec![name],
            cause,
            earlier_swap: None,
        });
    }
    if let Err(error) = progress.record() {
        report
            .warnings
            .push(format!("could not record binary promotion: {error}"));
    }
    report.promoted = std::mem::take(&mut progress.promoted);
    Ok(report)
}

fn check_component_stage(
    bin_dir: &Path,
    directory: &Path,
    source: &Path,
    staged: &StagedCandidate,
) -> io::Result<()> {
    require_owner_controlled(&fs::symlink_metadata(bin_dir)?, true, 0o022)?;
    require_owner_controlled(&fs::symlink_metadata(directory)?, true, 0o077)?;
    require_owner_controlled(&fs::symlink_metadata(source)?, false, 0o022)?;
    staged.verify_component_bytes(source)
}

#[cfg(unix)]
fn require_owner_controlled(metadata: &fs::Metadata, directory: bool, mask: u32) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    // SAFETY: geteuid takes no arguments and does not access caller memory.
    let owner = unsafe { libc::geteuid() };
    let required_kind = if directory {
        metadata.is_dir()
    } else {
        metadata.is_file()
    };
    if !required_kind || metadata.uid() != owner || metadata.mode() & mask != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "companion swap paths must be owner-controlled and must not be symbolic links",
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn require_owner_controlled(_: &fs::Metadata, _: bool, _: u32) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

pub(super) fn require_trusted_release_inputs(bin_dir: &Path, name: &str) -> io::Result<()> {
    for installed_input in [
        native_bin_name(name),
        format!(".{name}-release-identity.json"),
        format!(".{name}-source-sha256"),
    ] {
        match fs::symlink_metadata(bin_dir.join(installed_input)) {
            Ok(metadata) => require_owner_controlled(&metadata, false, 0o022)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[derive(Debug, Default)]
#[must_use]
pub struct SwapReport {
    /// Members whose staged executable was installed, in workspace set order.
    pub promoted: Vec<&'static str>,
    /// Best-effort receipt or provenance write failures.
    pub warnings: Vec<String>,
    pub failure: Option<SwapFailure>,
}

impl SwapReport {
    pub(super) fn preparation_failed(cause: io::Error) -> Self {
        Self {
            failure: Some(SwapFailure::Preparation(cause)),
            ..Self::default()
        }
    }
}

#[derive(Debug)]
pub enum SwapFailure {
    Preparation(io::Error),
    Swap {
        member: &'static str,
        cause: io::Error,
    },
    Settlement {
        unsettled: Vec<&'static str>,
        cause: io::Error,
        earlier_swap: Option<(&'static str, io::Error)>,
    },
    Finalization {
        cause: io::Error,
        earlier_settlement: Option<Box<SwapFailure>>,
    },
}

impl fmt::Display for SwapFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Preparation(cause) => write!(formatter, "cannot prepare binary swap: {cause}"),
            Self::Swap { member, cause } => write!(formatter, "{member} swap failed: {cause}"),
            Self::Finalization {
                cause,
                earlier_settlement,
            } => {
                write!(formatter, "workspace stamps unsettled: {cause}")?;
                if let Some(earlier) = earlier_settlement {
                    write!(formatter, " (settlement failed first: {earlier})")?;
                }
                Ok(())
            }
            Self::Settlement {
                unsettled,
                cause,
                earlier_swap,
            } => {
                write!(
                    formatter,
                    "stamps unsettled for {}: {cause}",
                    unsettled.join(", ")
                )?;
                if let Some((member, error)) = earlier_swap {
                    write!(
                        formatter,
                        "; set failed first: {member} swap failed: {error}"
                    )?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for SwapFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Preparation(cause)
            | Self::Finalization { cause, .. }
            | Self::Swap { cause, .. }
            | Self::Settlement { cause, .. } => Some(cause),
        }
    }
}

/// Install signed staged copies by link and rename, then settle members already installed.
///
/// Retention, swaps, settlement and provenance share the generation lock.
/// Settlement runs in set order and must not reacquire that lock. Its failure
/// preserves new executables and identifies the members whose settling stopped.
pub fn swap_staged(
    request: SwapRequest<'_>,
    mut settle: impl FnMut(&str, &StagedCandidate) -> io::Result<()>,
) -> SwapReport {
    match PreparedSwap::new(request) {
        Ok(prepared) => swap_prepared(
            prepared,
            ReleaseCheck::Skip,
            |_, name, staged| settle(name, staged),
            |_, _| Ok(()),
        ),
        Err(cause) => SwapReport::preparation_failed(cause),
    }
}

#[cfg(test)]
fn swap_with(
    request: SwapRequest<'_>,
    mut settle: impl FnMut(&str, &StagedCandidate) -> io::Result<()>,
    rename: impl FnMut(&Path, &Path) -> io::Result<()>,
    write_receipt: impl FnMut(&Path, &str, &ReleaseIdentity) -> io::Result<()>,
) -> SwapReport {
    match PreparedSwap::new(request) {
        Ok(prepared) => swap_prepared_with(
            prepared,
            ReleaseCheck::Skip,
            |_, name, staged| settle(name, staged),
            |_, _| Ok(()),
            rename,
            write_receipt,
        ),
        Err(cause) => SwapReport::preparation_failed(cause),
    }
}

#[derive(Clone, Copy)]
pub(super) enum ReleaseCheck {
    Skip,
    Workspace,
    Installer,
}

pub(super) fn swap_prepared(
    prepared: PreparedSwap<'_>,
    release_check: ReleaseCheck,
    settle: impl FnMut(&Path, &str, &StagedCandidate) -> io::Result<()>,
    finish: impl FnOnce(&Path, bool) -> io::Result<()>,
) -> SwapReport {
    swap_prepared_with(
        prepared,
        release_check,
        settle,
        finish,
        |from, to| fs::rename(from, to),
        write_release_identity,
    )
}

fn swap_prepared_with(
    prepared: PreparedSwap<'_>,
    release_check: ReleaseCheck,
    mut settle: impl FnMut(&Path, &str, &StagedCandidate) -> io::Result<()>,
    finish: impl FnOnce(&Path, bool) -> io::Result<()>,
    mut rename: impl FnMut(&Path, &Path) -> io::Result<()>,
    mut write_receipt: impl FnMut(&Path, &str, &ReleaseIdentity) -> io::Result<()>,
) -> SwapReport {
    let PreparedSwap {
        bin_dir,
        ordered,
        hold_token,
        bundle_digests,
        partial_install_identity,
    } = prepared;
    let mut report = SwapReport::default();
    let retained = if bundle_digests.is_some() {
        GenerationLock::acquire(&bin_dir).and_then(|lock| {
            PromotionProgress::retain_with_lock(lock, &NODE_BUNDLE_MEMBERS, ordered.len())
        })
    } else {
        PromotionProgress::retain(&bin_dir, ordered.len())
    };
    let mut progress = match retained {
        Ok(progress) => progress,
        Err(cause) => return SwapReport::preparation_failed(cause),
    };
    let mut checked_receipts = Vec::with_capacity(ordered.len());
    for (entry, source) in &ordered {
        let result = admit(&bin_dir, entry.staged, hold_token)
            .and_then(|()| checked_workspace_release(release_check, &bin_dir, source, entry));
        match result {
            Ok(receipt) => checked_receipts.push(receipt),
            Err(cause) => {
                report.failure = Some(SwapFailure::Swap {
                    member: entry.staged.member,
                    cause,
                });
                return report;
            }
        }
    }

    if let Some(identity) = partial_install_identity {
        let members: Vec<_> = ordered
            .iter()
            .map(|(entry, _)| (entry.staged.member, identity.clone()))
            .collect();
        if let Err(error) = require_installed_agreement(&members, &bin_dir) {
            return SwapReport::preparation_failed(io::Error::new(
                io::ErrorKind::InvalidData,
                error,
            ));
        }
    }

    let mut earlier_swap = None;
    for ((entry, source), checked_receipt) in ordered.iter().zip(&checked_receipts) {
        let name = entry.staged.member;
        let result = admit(&bin_dir, entry.staged, hold_token).and_then(|()| {
            let _member_lock = bundle_digests
                .map(|_| GenerationLock::try_member_lock(&bin_dir, name))
                .transpose()?;
            replace_binary(&bin_dir, name, source, |from, to| {
                if let Some(digests) = bundle_digests {
                    let digest = digests.get(name).ok_or_else(|| {
                        io::Error::other(format!("missing signed stage digest for {name}"))
                    })?;
                    verify_signed_digest(from, digest)?;
                }
                rename(from, to)
            })
        });
        if let Err(cause) = result {
            earlier_swap = Some((name, cause));
            break;
        }
        progress.promoted.push(name);
        progress.source_commits.push((name, entry.source_commit));
        if let Some(receipt) = checked_receipt.as_ref().or(entry.receipt)
            && let Err(error) = write_receipt(&bin_dir, name, receipt)
        {
            report.warnings.push(format!(
                "{name}: could not write new release receipt: {error}"
            ));
        }
    }

    let mut finalizer = FinishAfterSwap {
        bin_dir: &bin_dir,
        action: earlier_swap.is_none().then_some(finish),
    };
    for (index, (entry, _)) in ordered[..progress.promoted.len()].iter().enumerate() {
        if let Err(cause) = settle(&bin_dir, entry.staged.member, entry.staged) {
            report.failure = Some(SwapFailure::Settlement {
                unsettled: progress.promoted[index..].to_vec(),
                cause,
                earlier_swap: earlier_swap.take(),
            });
            break;
        }
    }
    if let Some((member, cause)) = earlier_swap {
        report.failure = Some(SwapFailure::Swap { member, cause });
    }
    if let Some(action) = finalizer.action.take()
        && let Err(cause) = action(&bin_dir, report.failure.is_none())
    {
        report.failure = Some(SwapFailure::Finalization {
            cause,
            earlier_settlement: report.failure.take().map(Box::new),
        });
    }
    if let Err(error) = progress.record() {
        report
            .warnings
            .push(format!("could not record binary promotion: {error}"));
    }
    report.promoted = std::mem::take(&mut progress.promoted);
    report
}

fn checked_workspace_release(
    check: ReleaseCheck,
    bin_dir: &Path,
    source: &Path,
    entry: &SwapMember<'_>,
) -> io::Result<Option<ReleaseIdentity>> {
    let (ReleaseCheck::Workspace | ReleaseCheck::Installer, Some(receipt)) = (check, entry.receipt)
    else {
        return Ok(None);
    };
    let name = entry.staged.member;
    require_trusted_release_inputs(bin_dir, name)?;
    recheck_component_release(name, source, bin_dir, receipt.clone(), probe_native_version)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::PermissionDenied, error))
}

type OrderedMembers<'a> = Vec<(&'a SwapMember<'a>, PathBuf)>;

pub(super) struct PreparedSwap<'a> {
    bin_dir: PathBuf,
    ordered: OrderedMembers<'a>,
    hold_token: Option<&'a str>,
    bundle_digests: Option<&'a BTreeMap<&'static str, String>>,
    partial_install_identity: Option<&'a Identity>,
}

impl<'a> PreparedSwap<'a> {
    pub(super) fn new(request: SwapRequest<'a>) -> io::Result<Self> {
        Self::with_order(request, &SET_MEMBERS, None)
    }

    pub(super) fn for_installer(
        request: SwapRequest<'a>,
        identity: &'a Identity,
    ) -> io::Result<Self> {
        let mut prepared = Self::new(request)?;
        if prepared.ordered.len() < SET_MEMBERS.len() {
            prepared.partial_install_identity = Some(identity);
        }
        Ok(prepared)
    }

    pub(super) fn for_bundle(
        request: SwapRequest<'a>,
        signed_digests: &'a BTreeMap<&'static str, String>,
    ) -> io::Result<Self> {
        Self::with_order(request, &NODE_BUNDLE_MEMBERS, Some(signed_digests))
    }

    fn with_order(
        request: SwapRequest<'a>,
        member_order: &[&'static str],
        bundle_digests: Option<&'a BTreeMap<&'static str, String>>,
    ) -> io::Result<Self> {
        let bin_dir = trusted_bin_dir(request.bin_dir)?;
        let mut ordered = Vec::with_capacity(member_order.len());
        for &name in member_order {
            let mut entries = request
                .members
                .iter()
                .filter(|entry| entry.staged.member == name);
            if let Some(entry) = entries.next() {
                if entries.next().is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("duplicate staged member: {name}"),
                    ));
                }
                let staged = entry.staged;
                if let Some(receipt) = entry.receipt
                    && (receipt.version != staged.version
                        || receipt.artifact_sha256 != staged.artifact_sha256)
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{name} release receipt does not match the staged artifact"),
                    ));
                }
                let directory = staged
                    .path()
                    .parent()
                    .ok_or_else(|| io::Error::other("staged member has no private directory"))?
                    .canonicalize()?;
                if directory.parent() != Some(bin_dir.as_path()) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{name} is staged outside the target bin directory"),
                    ));
                }
                ordered.push((entry, directory.join(native_bin_name(name))));
            }
        }
        if ordered.is_empty() || ordered.len() != request.members.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "provide staged workspace members",
            ));
        }

        Ok(Self {
            bin_dir,
            ordered,
            hold_token: request.hold_token,
            bundle_digests,
            partial_install_identity: None,
        })
    }

    pub(super) fn members(&self) -> impl ExactSizeIterator<Item = (&'a StagedCandidate, &Path)> {
        self.ordered
            .iter()
            .map(|(entry, path)| (entry.staged, path.as_path()))
    }
}

struct FinishAfterSwap<'a, F: FnOnce(&Path, bool) -> io::Result<()>> {
    bin_dir: &'a Path,
    action: Option<F>,
}

impl<F: FnOnce(&Path, bool) -> io::Result<()>> Drop for FinishAfterSwap<'_, F> {
    fn drop(&mut self) {
        // The requested renames completed. Refresh the runtime stamp even when a
        // member callback unwinds, before the promotion record releases the lock.
        if let Some(action) = self.action.take()
            && action(self.bin_dir, false).is_err()
        {
            tracing::warn!("could not finish workspace stamps during unwind");
        }
    }
}

fn admit(bin_dir: &Path, staged: &StagedCandidate, hold_token: Option<&str>) -> io::Result<()> {
    if let Some(reason) = promotion_refusal(
        bin_dir,
        staged.member,
        Some(&staged.version),
        hold_token,
        SystemTime::now(),
    ) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, reason));
    }
    Ok(())
}

fn replace_binary(
    bin_dir: &Path,
    member: &str,
    staged: &Path,
    rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    require_regular_stage(staged)?;
    let receipt = bin_dir.join(format!(".{member}-release-identity.json"));
    let backup = save_outgoing_receipt(bin_dir, &receipt)?;
    match fs::remove_file(&receipt) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }

    if let Err(replace) = install_binary_link(bin_dir, member, staged, rename) {
        if let Some(backup) = backup
            && let Err(restore) = fs::rename(backup.path().join("receipt"), &receipt)
        {
            return Err(io::Error::new(
                replace.kind(),
                format!("{replace}; could not restore outgoing release receipt: {restore}"),
            ));
        }
        return Err(replace);
    }
    Ok(())
}

fn install_binary_link(
    bin_dir: &Path,
    member: &str,
    staged: &Path,
    rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    // Keep the probed stage path for a deferred exec scan on macOS.
    let name = native_bin_name(member);
    let link = bin_dir.join(format!(".{name}-install-{}", uuid::Uuid::new_v4().simple()));
    fs::hard_link(staged, &link)?;
    rename(&link, &bin_dir.join(&name)).inspect_err(|_| {
        if let Err(error) = fs::remove_file(&link) {
            tracing::warn!(error_kind = ?error.kind(), "could not remove install link");
        }
    })
}

pub(super) fn require_regular_stage(staged: &Path) -> io::Result<()> {
    if !staged.symlink_metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "staged executable must be a regular file",
        ));
    }
    Ok(())
}

fn save_outgoing_receipt(bin_dir: &Path, receipt: &Path) -> io::Result<Option<StagingDirectory>> {
    let mut source = match open_regular(receipt) {
        Ok(file) => file,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    // Stream the exact bytes before removing the live receipt. A private sibling
    // permits atomic restoration and keeps malformed or large receipts opaque.
    let backup = StagingDirectory::create(bin_dir, "release-receipt-backup")?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut copy = options.open(backup.path().join("receipt"))?;
    io::copy(&mut source, &mut copy)?;
    copy.sync_all()?;
    Ok(Some(backup))
}

struct PromotionProgress<'a> {
    lock: GenerationLock,
    promoted: Vec<&'static str>,
    source_commits: Vec<(&'static str, Option<&'a str>)>,
}

impl PromotionProgress<'_> {
    fn retain(bin_dir: &Path, member_count: usize) -> io::Result<Self> {
        let managed: Vec<&str> = MANAGED_BIN_VERSION_PINS
            .iter()
            .map(|pin| pin.name)
            .collect();
        Self::retain_with_lock(GenerationLock::acquire(bin_dir)?, &managed, member_count)
    }

    fn retain_with_lock(
        mut lock: GenerationLock,
        managed: &[&str],
        member_count: usize,
    ) -> io::Result<Self> {
        lock.retain_outgoing(managed, SystemTime::now())?;
        Ok(Self {
            lock,
            promoted: Vec::with_capacity(member_count),
            source_commits: Vec::with_capacity(member_count),
        })
    }

    fn record(&mut self) -> io::Result<()> {
        self.lock.record_promotion(
            &self.promoted,
            None,
            &self.source_commits,
            SystemTime::now(),
        )
    }
}

impl Drop for PromotionProgress<'_> {
    fn drop(&mut self) {
        // A settlement callback can unwind after an irreversible rename.
        // On normal return the report has already taken the recorded members.
        if !self.promoted.is_empty() && self.record().is_err() {
            tracing::warn!("could not record binary promotion during unwind");
        }
    }
}
