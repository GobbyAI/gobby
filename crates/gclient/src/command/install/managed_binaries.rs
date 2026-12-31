use std::path::{Path, PathBuf};

use gobby_core::installed_set::native_bin_name;
use gobby_core::version_pins::{ManagedBinaryPin, MANAGED_BIN_VERSION_PINS};

// Until S3-NAME, the Homebrew wrapper still supplies the Python-era helper list.
const HOMEBREW_HELPERS: [(&str, &str); 4] = [
    ("gcode", "gobby-code"),
    ("ghook", "gobby-hooks"),
    ("gterm", "gobby-terminal"),
    ("gclient", "gobby-client"),
];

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
    _homebrew: bool,
    _current: impl FnMut(&ManagedBinaryPin) -> bool,
) -> NativeInstallPlan {
    NativeInstallPlan {
        daemon: None,
        helpers: Vec::new(),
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
        let minimum = MANAGED_BIN_VERSION_PINS
            .iter()
            .find(|pin| pin.name == name)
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
