//! Acquisition decisions and staged promotion for managed binaries.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use gobby_core::durable_file::durable_replace;
use gobby_core::installed_set::promotion::preflight_candidates;
use gobby_core::installed_set::promotion::release::native::{
    admit_workspace_binary_release, probe_native_version, AdmissionRequest,
};
use gobby_core::installed_set::promotion::release::workspace::workspace_source_identity;
use gobby_core::installed_set::promotion::release::ReleaseIdentity;
use gobby_core::installed_set::promotion::signing::CodesignIdentity;
use gobby_core::installed_set::promotion::stage::{
    stage_candidate, stage_component_candidate, ComponentStageRequest, StageRequest,
};
use gobby_core::installed_set::promotion::stamps::{
    promote_staged_install, workspace_bin_dir, WorkspaceRequest,
};
use gobby_core::installed_set::promotion::swap::{
    swap_staged_component, ComponentSwapRequest, SwapMember, SwapReport, SwapRequest,
};
use gobby_core::installed_set::{
    native_bin_name, probe_member, render_identity, Identity, IDENTITY_STAMP_NAME, SET_MEMBERS,
};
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
pub enum Acquisition {
    Workspace,
    PublishedRelease,
}

#[derive(Debug, PartialEq, Eq)]
pub struct BinaryInstall {
    pub name: &'static str,
    pub acquisition: Acquisition,
}

#[derive(Debug, PartialEq, Eq)]
pub struct NativeInstallPlan {
    pub daemon: Option<BinaryInstall>,
    pub helpers: Vec<BinaryInstall>,
}

pub fn plan_native_install(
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

/// A completed workspace build and the source identity captured before building it.
pub struct WorkspaceCandidate<'a> {
    pub name: &'static str,
    pub path: &'a Path,
    pub source_identity: &'a str,
}

/// Destination and promotion policy selected by the installer.
pub struct PromotionTarget<'a> {
    pub bin_dir: &'a Path,
    pub hold_token: Option<&'a str>,
    pub signing_identity: Option<&'a CodesignIdentity>,
}

/// Admit and stage every supplied coherent-set member before any replacement.
/// The report includes any members installed before a swap or settlement failure.
pub fn promote_workspace_install(
    target: &PromotionTarget<'_>,
    root: &Path,
    expected: &Identity,
    candidates: &[WorkspaceCandidate<'_>],
) -> Result<SwapReport, String> {
    let mut paths = BTreeMap::new();
    for candidate in candidates {
        if paths
            .insert(candidate.name.to_owned(), candidate.path.to_path_buf())
            .is_some()
        {
            return Err(format!("duplicate workspace candidate {}", candidate.name));
        }
    }
    let bin_dir = workspace_bin_dir(target.bin_dir)
        .map_err(|error| format!("refusing workspace installer promotion: {error}"))?;
    let preflight = preflight_candidates(&paths, &bin_dir, false)?;
    if let Some((name, observed)) = preflight
        .members
        .iter()
        .find(|(_, observed)| observed != expected)
    {
        return Err(schema_mismatch(name, expected, observed));
    }

    let receipts = candidates
        .iter()
        .map(|candidate| {
            admit_install_candidate(target, root, &bin_dir, candidate)
                .map(|receipt| (candidate.name, receipt))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let stages = candidates
        .iter()
        .map(|candidate| {
            let name = candidate.name;
            let receipt = &receipts[name];
            stage_candidate(
                StageRequest {
                    member: name,
                    source: candidate.path,
                    bin_dir: &bin_dir,
                    version: &receipt.version,
                    allow_unstamped_ghook: false,
                },
                target.signing_identity,
                |path| verify_staged_member(path, name, &receipt.version, expected),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    for candidate in candidates {
        require_current_workspace_source(root, candidate)?;
    }
    let members: Vec<_> = stages
        .iter()
        .zip(candidates)
        .map(|(staged, candidate)| SwapMember {
            staged,
            receipt: receipts.get(candidate.name),
            source_commit: None,
        })
        .collect();
    let stamp_partial_daemon =
        members.len() < SET_MEMBERS.len() && receipts.contains_key("gdaemon");
    Ok(promote_staged_install(
        WorkspaceRequest {
            swap: SwapRequest {
                bin_dir: &bin_dir,
                members: &members,
                hold_token: target.hold_token,
            },
            identity: expected,
            metadata: None,
        },
        |name| settle_set_member(&bin_dir, name, &receipts[name].version),
        || {
            if stamp_partial_daemon {
                durable_replace(
                    &bin_dir.join(IDENTITY_STAMP_NAME),
                    format!("{}\n", serde_json::to_string(expected)?).as_bytes(),
                    0o644,
                )?;
            }
            Ok(())
        },
    ))
}

/// Promote a workspace companion through its signed component path.
/// The report distinguishes admission failure from failure after replacement.
pub fn promote_workspace_companion(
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
    let receipt = admit_install_candidate(target, root, &bin_dir, candidate)?;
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

fn admit_install_candidate(
    target: &PromotionTarget<'_>,
    root: &Path,
    bin_dir: &Path,
    candidate: &WorkspaceCandidate<'_>,
) -> Result<ReleaseIdentity, String> {
    let name = candidate.name;
    let pin = binary_pin(name).ok_or_else(|| format!("unknown managed binary {name}"))?;
    let floor = version_tuple(pin.version)
        .ok_or_else(|| format!("{name}: invalid managed version pin {}", pin.version))?;
    require_current_workspace_source(root, candidate)?;
    let receipt = admit_workspace_binary_release(
        root,
        AdmissionRequest {
            name,
            candidate: candidate.path,
            bin_dir,
            workspace: true,
            source_identity: Some(candidate.source_identity),
            hold_token: target.hold_token,
            now: SystemTime::now(),
        },
    )?;
    if !meets_floor(&receipt.version, floor) {
        return Err(format!(
            "{name}: candidate {} does not satisfy required version {}",
            receipt.version, pin.version
        ));
    }
    Ok(receipt)
}

fn verify_staged_member(
    path: &Path,
    name: &str,
    version: &str,
    expected: &Identity,
) -> Result<(), String> {
    let observed = probe_member(path, name)?;
    if &observed != expected {
        return Err(schema_mismatch(name, expected, &observed));
    }
    let staged_version = probe_native_version(path);
    if staged_version.as_deref() != Some(version) {
        return Err(format!(
            "{name}: staged executable reports version {}, expected {version}",
            staged_version.as_deref().unwrap_or("unavailable")
        ));
    }
    Ok(())
}

fn schema_mismatch(name: &str, expected: &Identity, observed: &Identity) -> String {
    format!(
        "{name} schema identity mismatch: expected {}, observed {}",
        render_identity(Some(expected)),
        render_identity(Some(observed))
    )
}

fn settle_set_member(bin_dir: &Path, name: &str, version: &str) -> io::Result<()> {
    durable_replace(
        &bin_dir.join(format!(".{name}-version")),
        format!("{version}\n").as_bytes(),
        0o644,
    )?;
    if name == "ghook" {
        let provenance = serde_json::json!({
            "install_method": "workspace",
            "install_source_url": null,
            "installed_at": chrono::Utc::now().to_rfc3339(),
            "installed_version": version,
        });
        if let Err(error) = durable_replace(
            &bin_dir.join(".ghook-install.json"),
            format!("{provenance}\n").as_bytes(),
            0o644,
        ) {
            tracing::warn!(%error, "ghook: failed writing install sidecar");
        }
    }
    Ok(())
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
pub struct VerifiedHelper {
    pub name: &'static str,
    pub path: PathBuf,
    pub version: String,
}

pub fn verify_homebrew_helpers(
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
