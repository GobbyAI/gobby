use std::fs;
use std::path::{Path, PathBuf};

use gobby_core::installed_set::{native_bin_name, validate_identity};
use gobby_core::version_pins::MANAGED_BIN_VERSION_PINS;
use serde_json::json;

#[path = "../src/command/install/managed_binaries.rs"]
mod managed_binaries;

use managed_binaries::{
    plan_native_install, promote_workspace_companion, promote_workspace_install,
    verify_homebrew_helpers, Acquisition, BinaryInstall, PromotionTarget, VerifiedHelper,
    WorkspaceCandidate,
};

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
fn workspace_install_reports_missing_member_before_probing_other_candidates() {
    let temp = tempfile::tempdir().unwrap();
    let artifacts = temp.path().join("artifacts");
    let installed = temp.path().join("bin");
    fs::create_dir(&artifacts).unwrap();
    fs::create_dir(&installed).unwrap();
    let gcode = binary(&artifacts, "gcode");
    let gdaemon = binary(&artifacts, "gdaemon");
    let ghook = binary(&artifacts, "ghook");
    fs::write(&gcode, b"not an executable").unwrap();
    fs::write(&ghook, b"not an executable").unwrap();
    let old_gcode = binary(&installed, "gcode");
    fs::write(&old_gcode, b"installed gcode").unwrap();

    let target = PromotionTarget {
        bin_dir: &installed,
        hold_token: None,
        signing_identity: None,
    };
    let expected = validate_identity(&json!({
        "runner_protocol": 1,
        "baseline_version": 1,
        "latest_version": 1,
        "baseline_checksum": "baseline",
        "latest_checksum": "latest",
        "assets_root_hash": "assets",
    }))
    .unwrap();
    let candidates =
        [("gcode", &gcode), ("gdaemon", &gdaemon), ("ghook", &ghook)].map(|(name, path)| {
            WorkspaceCandidate {
                name,
                path,
                source_identity: "unused before candidate admission",
            }
        });

    let error = promote_workspace_install(&target, temp.path(), &expected, &candidates)
        .expect_err("the missing candidate must be detected before probing gcode");

    assert!(
        error.contains("workspace binary set member gdaemon is missing"),
        "{error}"
    );
    assert_eq!(fs::read(&old_gcode).unwrap(), b"installed gcode");
}

#[test]
fn workspace_companion_promotion_refuses_coherent_set_members() {
    let temp = tempfile::tempdir().unwrap();
    let installed = temp.path().join("bin");
    fs::create_dir(&installed).unwrap();
    let old_gcode = binary(&installed, "gcode");
    fs::write(&old_gcode, b"installed gcode").unwrap();
    let path = binary(temp.path(), "gcode");
    let target = PromotionTarget {
        bin_dir: &installed,
        hold_token: None,
        signing_identity: None,
    };
    let candidate = WorkspaceCandidate {
        name: "gcode",
        path: &path,
        source_identity: "unused before candidate admission",
    };

    let error = promote_workspace_companion(&target, temp.path(), &candidate)
        .expect_err("gcode must use coherent set promotion");

    assert!(
        error.contains("gcode is not a workspace companion"),
        "{error}"
    );
    assert_eq!(fs::read(&old_gcode).unwrap(), b"installed gcode");
}

#[test]
fn homebrew_keeps_early_daemon_provision_and_skips_native_helpers() {
    let mut checked = Vec::new();
    let plan = plan_native_install(true, |pin| {
        checked.push(pin.name);
        false
    });

    assert_eq!(checked, ["gdaemon"]);
    assert_eq!(
        plan.daemon,
        Some(BinaryInstall {
            name: "gdaemon",
            acquisition: Acquisition::Workspace,
        })
    );
    assert!(plan.helpers.is_empty());
}

#[test]
fn native_install_keeps_schema_members_on_the_workspace_path() {
    let plan = plan_native_install(false, |pin| pin.name == "gdaemon");

    assert!(plan.daemon.is_none());
    let helpers: Vec<_> = plan.helpers.iter().map(|helper| helper.name).collect();
    assert_eq!(helpers, ["gcode", "ghook", "gterm", "gclient", "gmcp"]);
    for helper in plan.helpers {
        let pin = MANAGED_BIN_VERSION_PINS
            .iter()
            .find(|pin| pin.name == helper.name)
            .unwrap();
        let acquisition = if matches!(pin.name, "gcode" | "ghook") || !pin.published {
            Acquisition::Workspace
        } else {
            Acquisition::PublishedRelease
        };
        assert_eq!(helper.acquisition, acquisition, "{}", pin.name);
    }
}

#[test]
fn native_install_rechecks_unpublished_companions_even_at_the_version_floor() {
    let plan = plan_native_install(false, |_| true);

    assert!(plan.daemon.is_none());
    let helpers: Vec<_> = plan.helpers.iter().map(|helper| helper.name).collect();
    let unpublished: Vec<_> = ["gterm", "gclient", "gmcp"]
        .into_iter()
        .filter(|name| !gobby_core::version_pins::is_published(name))
        .collect();
    assert_eq!(helpers, unpublished);
    assert!(plan
        .helpers
        .iter()
        .all(|helper| helper.acquisition == Acquisition::Workspace));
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

    assert!(error.contains("gcode: missing"), "{error}");
    assert!(error.contains("ghook: stale (found 0.0.1"), "{error}");
    assert!(error.contains("gterm: unversioned"), "{error}");
    assert!(error.contains(floor("ghook")), "{error}");
    assert!(error.contains("GobbyAI/tap/gobby-hooks"), "{error}");
    assert!(!error.contains("gclient"), "{error}");
}
