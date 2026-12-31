use std::path::{Path, PathBuf};
use std::time::SystemTime;

use gobby_core::installed_set::promotion::release::native::{
    admit_workspace_binary_release, AdmissionRequest,
};
use gobby_core::installed_set::promotion::release::workspace::workspace_source_identity;
use gobby_core::installed_set::promotion::signing::CodesignIdentity;
use gobby_core::installed_set::promotion::stage::{
    stage_component_candidate, ComponentStageRequest,
};
use gobby_core::installed_set::promotion::stamps::workspace_bin_dir;
use gobby_core::installed_set::promotion::swap::{
    swap_staged_component, ComponentSwapRequest, SwapReport,
};
use gobby_core::installed_set::{native_bin_name, Identity, SET_MEMBERS};
use gobby_core::version_pins::{ManagedBinaryPin, MANAGED_BIN_VERSION_PINS};

// Until S3-NAME, the Homebrew wrapper still supplies the Python-era helper list.
const HOMEBREW_HELPERS: [(&str, &str); 4] = [
    ("gcode", "gobby-code"),
    ("ghook", "gobby-hooks"),
    ("gterm", "gobby-terminal"),
    ("gclient", "gobby-client"),
];
const NATIVE_HELPERS: [&str; 5] = ["gcode", "ghook", "gterm", "gclient", "gmcp"];

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Acquisition {
    Workspace,
    PublishedRelease,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct BinaryInstall {
    pub name: &'static str,
    pub acquisition: Acquisition,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct NativeInstallPlan {
    pub daemon: Option<BinaryInstall>,
    pub helpers: Vec<BinaryInstall>,
}

pub(super) fn plan_native_install(
    homebrew: bool,
    mut current: impl FnMut(&ManagedBinaryPin) -> bool,
) -> NativeInstallPlan {
    let daemon = binary_pin("gdaemon")
        .filter(|pin| !current(pin))
        .map(|pin| BinaryInstall {
            name: pin.name,
            acquisition: Acquisition::Workspace,
        });
    let mut helpers = Vec::new();
    if !homebrew {
        for pin in NATIVE_HELPERS.into_iter().filter_map(binary_pin) {
            let set_member = SET_MEMBERS.contains(&pin.name);
            // Unpublished companions need a workspace source check even when
            // the installed executable already reports the version floor.
            if (set_member || pin.published) && current(pin) {
                continue;
            }
            let acquisition = if set_member || !pin.published {
                Acquisition::Workspace
            } else {
                Acquisition::PublishedRelease
            };
            helpers.push(BinaryInstall {
                name: pin.name,
                acquisition,
            });
        }
    }
    NativeInstallPlan { daemon, helpers }
}

fn binary_pin(name: &str) -> Option<&'static ManagedBinaryPin> {
    MANAGED_BIN_VERSION_PINS.iter().find(|pin| pin.name == name)
}

pub(super) struct WorkspaceCandidate<'a> {
    pub name: &'static str,
    pub path: &'a Path,
    pub source_identity: &'a str,
}

pub(super) struct PromotionTarget<'a> {
    pub bin_dir: &'a Path,
    pub hold_token: Option<&'a str>,
    pub signing_identity: Option<&'a CodesignIdentity>,
}

pub(super) fn promote_workspace_install(
    _target: &PromotionTarget<'_>,
    _root: &Path,
    _expected: &Identity,
    _candidates: &[WorkspaceCandidate<'_>],
) -> Result<SwapReport, String> {
    Err("workspace installer promotion is unavailable".to_owned())
}

pub(super) fn promote_workspace_companion(
    target: &PromotionTarget<'_>,
    root: &Path,
    candidate: &WorkspaceCandidate<'_>,
) -> Result<SwapReport, String> {
    let name = candidate.name;
    if SET_MEMBERS.contains(&name) || !NATIVE_HELPERS.contains(&name) {
        return Err(format!("{name} is not a workspace companion"));
    }
    let bin_dir = workspace_bin_dir(target.bin_dir)
        .map_err(|error| format!("refusing to promote {name}: {error}"))?;
    require_current_workspace_source(root, candidate)?;
    let receipt = admit_workspace_binary_release(
        root,
        AdmissionRequest {
            name,
            candidate: candidate.path,
            bin_dir: &bin_dir,
            workspace: true,
            source_identity: Some(candidate.source_identity),
            hold_token: target.hold_token,
            now: SystemTime::now(),
        },
    )?;
    let staged = stage_component_candidate(
        ComponentStageRequest {
            member: name,
            source: candidate.path,
            bin_dir: &bin_dir,
            identity: &receipt,
        },
        target.signing_identity,
    )?;
    require_current_workspace_source(root, candidate)?;
    Ok(swap_staged_component(ComponentSwapRequest {
        bin_dir: &bin_dir,
        staged: &staged,
        hold_token: target.hold_token,
        source_commit: None,
    }))
}

fn require_current_workspace_source(
    root: &Path,
    candidate: &WorkspaceCandidate<'_>,
) -> Result<(), String> {
    if workspace_source_identity(root, candidate.name)? == candidate.source_identity {
        Ok(())
    } else {
        Err(format!(
            "{}: workspace source changed since the build began; rebuild it",
            candidate.name
        ))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct VerifiedHelper {
    pub name: &'static str,
    pub path: PathBuf,
    pub version: String,
}

pub(super) fn verify_homebrew_helpers(
    bin_dir: &Path,
    mut find_on_path: impl FnMut(&str) -> Option<PathBuf>,
    mut probe_version: impl FnMut(&Path) -> Option<String>,
) -> Result<Vec<VerifiedHelper>, String> {
    let mut verified = Vec::with_capacity(HOMEBREW_HELPERS.len());
    let mut failures = Vec::new();
    for (name, formula) in HOMEBREW_HELPERS {
        let minimum = binary_pin(name)
            .map(|pin| pin.version)
            .ok_or_else(|| format!("Homebrew helper {name} has no version pin"))?;
        let floor = version_tuple(minimum)
            .ok_or_else(|| format!("Homebrew helper {name} has an invalid version pin"))?;
        let local = bin_dir.join(native_bin_name(name));
        if let Some(version) = probe_version(&local).filter(|version| meets_floor(version, floor)) {
            verified.push(VerifiedHelper {
                name,
                path: local,
                version,
            });
            continue;
        }
        let reason = match find_on_path(name) {
            None => "missing".to_owned(),
            Some(path) => match probe_version(&path) {
                Some(version) if meets_floor(&version, floor) => {
                    verified.push(VerifiedHelper {
                        name,
                        path,
                        version,
                    });
                    continue;
                }
                Some(version) => format!("stale (found {version} at {})", path.display()),
                None => format!("unversioned ({})", path.display()),
            },
        };
        failures.push(format!(
            "{name}: {reason}. Requires {minimum}. Install or upgrade GobbyAI/tap/{formula}."
        ));
    }

    if failures.is_empty() {
        Ok(verified)
    } else {
        Err(format!(
            "Homebrew-managed Gobby requires helper binaries satisfying pinned floors.\n{}",
            failures.join("\n")
        ))
    }
}

fn meets_floor(version: &str, floor: [u64; 4]) -> bool {
    version_tuple(version).is_some_and(|version| version >= floor)
}

fn version_tuple(version: &str) -> Option<[u64; 4]> {
    let version = version.trim();
    let number = version.strip_prefix('v').unwrap_or(version);
    let mut parts = number.split(['-', '+']).next()?.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    let revision = parts.next().unwrap_or("0").parse().ok()?;
    parts
        .next()
        .is_none()
        .then_some([major, minor, patch, revision])
}
