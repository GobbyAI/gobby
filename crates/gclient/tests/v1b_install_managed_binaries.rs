use std::path::{Path, PathBuf};

use gobby_core::installed_set::native_bin_name;
use gobby_core::version_pins::MANAGED_BIN_VERSION_PINS;

#[path = "../src/command/install/managed_binaries.rs"]
mod managed_binaries;

use managed_binaries::{VerifiedHelper, verify_homebrew_helpers};

fn floor(name: &str) -> &'static str {
    MANAGED_BIN_VERSION_PINS
        .iter()
        .find(|pin| pin.name == name)
        .expect("managed helper must have a pin")
        .version
}

fn binary(directory: &Path, name: &str) -> PathBuf {
    directory.join(native_bin_name(name))
}

#[test]
fn homebrew_prefers_a_current_local_helper_and_skips_a_stale_local_helper() {
    let temp = tempfile::tempdir().unwrap();
    let local = temp.path().join("managed-bin");
    let brew = temp.path().join("brew-bin");
    let names = ["gcode", "ghook", "gterm", "gclient"];
    let mut path_lookups = Vec::new();

    let helpers = verify_homebrew_helpers(
        &local,
        |name| {
            path_lookups.push(name.to_owned());
            Some(binary(&brew, name))
        },
        |path| {
            if path == binary(&local, "gcode") {
                return Some(floor("gcode").to_owned());
            }
            if path == binary(&local, "ghook") {
                return Some("0.0.1".to_owned());
            }
            names
                .iter()
                .find(|name| path == binary(&brew, name))
                .map(|name| floor(name).to_owned())
        },
    )
    .expect("the local and PATH helpers together satisfy all floors");

    let expected = names.map(|name| VerifiedHelper {
        name,
        path: binary(if name == "gcode" { &local } else { &brew }, name),
        version: floor(name).to_owned(),
    });
    assert_eq!(helpers, expected);
    assert_eq!(path_lookups, ["ghook", "gterm", "gclient"]);
}

#[test]
fn homebrew_reports_missing_stale_and_unversioned_helpers_together() {
    let temp = tempfile::tempdir().unwrap();
    let local = temp.path().join("managed-bin");
    let brew = temp.path().join("brew-bin");

    let error = verify_homebrew_helpers(
        &local,
        |name| (name != "gcode").then(|| binary(&brew, name)),
        |path| {
            if path == binary(&brew, "ghook") {
                Some("0.0.1".to_owned())
            } else if path == binary(&brew, "gclient") {
                Some(floor("gclient").to_owned())
            } else {
                None
            }
        },
    )
    .expect_err("one healthy helper cannot satisfy the full Homebrew check");

    assert!(error.contains("gcode") && error.contains("missing"), "{error}");
    assert!(error.contains("ghook") && error.contains("0.0.1"), "{error}");
    assert!(
        error.contains("gterm") && error.contains("unversioned"),
        "{error}"
    );
    assert!(error.contains(floor("ghook")), "{error}");
    assert!(error.contains("GobbyAI/tap/gobby-hooks"), "{error}");
    assert!(!error.contains("gclient"), "{error}");
}
