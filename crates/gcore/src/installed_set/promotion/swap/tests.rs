use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::super::stage::{StageRequest, stage_with};
use super::*;
use crate::installed_set::native_bin_name;

const VERSION: &str = "1.2.3";
const OUTGOING_RECEIPT: &[u8] = b"{ \"version\":\"1.2.2\" }\n\n";

struct Install {
    root: TempDir,
    bin: PathBuf,
}

impl Install {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        Self { root, bin }
    }

    fn binary(&self, member: &str) -> PathBuf {
        self.bin.join(native_bin_name(member))
    }

    fn receipt(&self, member: &str) -> PathBuf {
        self.bin.join(format!(".{member}-release-identity.json"))
    }

    fn stage(&self, member: &str) -> StagedCandidate {
        fs::write(self.binary(member), b"outgoing").unwrap();
        fs::write(self.receipt(member), OUTGOING_RECEIPT).unwrap();
        let source = self.root.path().join(member);
        fs::write(&source, b"unsigned").unwrap();
        stage_with(
            StageRequest {
                member,
                source: &source,
                bin_dir: &self.bin,
                version: VERSION,
                allow_unstamped_ghook: true,
            },
            |path| fs::write(path, b"signed").map_err(|error| error.to_string()),
            |_| Ok((2, Vec::new())),
            |_| Ok(()),
        )
        .unwrap()
    }

    fn request<'a>(&'a self, members: &'a [SwapMember<'a>]) -> SwapRequest<'a> {
        SwapRequest {
            bin_dir: &self.bin,
            members,
            hold_token: None,
        }
    }

    fn state_path(&self) -> PathBuf {
        self.bin.join("generations/state.json")
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.state_path()).unwrap()).unwrap()
    }
}

fn receipt() -> ReleaseIdentity {
    ReleaseIdentity {
        artifact_sha256: "ceffe727ab2fa2c7c3322ee4a1aa0c2d2a4664836c2133df93dd15055bb617be".into(),
        source_identity: "b".repeat(64),
        version: VERSION.into(),
    }
}

fn member<'a>(staged: &'a StagedCandidate, receipt: &'a ReleaseIdentity) -> SwapMember<'a> {
    SwapMember {
        staged,
        receipt: Some(receipt),
        source_commit: Some("fixture-commit"),
    }
}

fn rename(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}

#[test]
#[cfg(unix)]
fn swaps_signed_inode_and_records_installed_bytes() {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;

    let install = Install::new();
    let stage = install.stage("gcode");
    let receipt = receipt();
    let mut outgoing = fs::File::open(install.binary("gcode")).unwrap();
    let staged_inode = fs::metadata(stage.path()).unwrap().ino();
    let report = swap_staged(install.request(&[member(&stage, &receipt)]), |name, _| {
        assert_eq!(name, "gcode");
        assert_eq!(fs::read(install.binary(name))?, b"signed");
        Ok(())
    });

    assert_eq!(report.promoted, ["gcode"]);
    assert!(report.failure.is_none(), "{report:?}");
    let mut old_bytes = Vec::new();
    outgoing.read_to_end(&mut old_bytes).unwrap();
    assert_eq!(old_bytes, b"outgoing");
    assert_eq!(
        fs::metadata(install.binary("gcode")).unwrap().ino(),
        staged_inode
    );
    assert_eq!(
        fs::read(install.root.path().join("gcode")).unwrap(),
        b"unsigned"
    );
    let current: Value =
        serde_json::from_slice(&fs::read(install.receipt("gcode")).unwrap()).unwrap();
    assert_eq!(current, serde_json::to_value(&receipt).unwrap());
    let state = install.state();
    let installed = &state["installed"]["gcode"];
    assert_eq!(installed["source_commit"], "fixture-commit");
    assert_eq!(
        installed["sha256"],
        super::super::release::file_digest(&install.binary("gcode")).unwrap()
    );
}

#[test]
fn state_written_after_staging_refuses_hold_and_burn_before_rename() {
    let install = Install::new();
    let stage = install.stage("gcode");
    let receipt = receipt();
    fs::create_dir(install.bin.join("generations")).unwrap();
    for (state, message) in [
        (
            json!({"hold": {"token": "required", "expires_at": "2999-01-01T00:00:00Z", "first_seq": 1}}),
            "held",
        ),
        (json!({"burned": {"gcode": {VERSION: {}}}}), "burned"),
    ] {
        fs::write(install.state_path(), serde_json::to_vec(&state).unwrap()).unwrap();
        let report = swap_staged(install.request(&[member(&stage, &receipt)]), |_, _| {
            panic!("refused swap must not settle")
        });
        assert!(
            matches!(report.failure, Some(SwapFailure::Swap { member: "gcode", ref cause }) if cause.to_string().contains(message)),
            "{report:?}"
        );
        assert!(report.promoted.is_empty());
        assert_eq!(fs::read(install.binary("gcode")).unwrap(), b"outgoing");
        assert_eq!(
            fs::read(install.receipt("gcode")).unwrap(),
            OUTGOING_RECEIPT
        );
    }
}

#[test]
fn interrupted_rename_restores_exact_receipt_for_still_installed_binary() {
    let install = Install::new();
    let stage = install.stage("gcode");
    let receipt = receipt();
    let report = swap_with(
        install.request(&[member(&stage, &receipt)]),
        |_, _| panic!("failed rename must not settle"),
        |_, _| {
            assert!(!install.receipt("gcode").exists());
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "injected rename interrupt",
            ))
        },
        |_, _, _| panic!("failed rename must not write a fresh receipt"),
    );

    assert!(
        matches!(report.failure, Some(SwapFailure::Swap { member: "gcode", ref cause }) if cause.kind() == io::ErrorKind::Interrupted),
        "{report:?}"
    );
    assert_eq!(fs::read(install.binary("gcode")).unwrap(), b"outgoing");
    assert_eq!(
        fs::read(install.receipt("gcode")).unwrap(),
        OUTGOING_RECEIPT
    );
    assert!(install.state()["installed"].get("gcode").is_none());
}

#[test]
fn installer_admission_checks_successor_identity_before_rename() {
    use crate::installed_set::{IDENTITY_STAMP_NAME, validate_identity};

    let install = Install::new();
    let stage = install.stage("gcode");
    let receipt = receipt();
    let stamp = install.bin.join(IDENTITY_STAMP_NAME);
    let preflight = json!({
        "runner_protocol": 1,
        "baseline_version": 1,
        "latest_version": 2,
        "baseline_checksum": "base",
        "latest_checksum": "latest",
        "assets_root_hash": "root",
    });
    fs::write(&stamp, serde_json::to_vec(&preflight).unwrap()).unwrap();
    let expected = validate_identity(&preflight).unwrap();
    super::super::require_installed_agreement(&[("gcode", expected.clone())], &install.bin)
        .unwrap();
    let mut successor = preflight;
    successor["latest_version"] = json!(3);
    let successor = serde_json::to_vec(&successor).unwrap();
    {
        let _lock = GenerationLock::acquire(&install.bin).unwrap();
        fs::write(&stamp, &successor).unwrap();
    }

    let members = [member(&stage, &receipt)];
    let prepared = PreparedSwap::for_installer(install.request(&members), &expected).unwrap();
    let report = swap_prepared_with(
        prepared,
        ReleaseCheck::Skip,
        |_, _, _| panic!("refused admission must not settle"),
        |_, _| Ok(()),
        |_, _| {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "fixture disables rename",
            ))
        },
        |_, _, _| panic!("refused admission must not write a release receipt"),
    );

    assert!(report.promoted.is_empty());
    assert_eq!(fs::read(install.binary("gcode")).unwrap(), b"outgoing");
    assert_eq!(
        fs::read(install.receipt("gcode")).unwrap(),
        OUTGOING_RECEIPT
    );
    assert_eq!(fs::read(stamp).unwrap(), successor);
    let failure = report
        .failure
        .expect("installer must refuse stale admission");
    assert!(
        failure.to_string().contains("gcode embedded identity"),
        "{failure}"
    );
}

#[test]
fn failed_new_receipt_never_leaves_the_old_receipt_beside_new_bytes() {
    let install = Install::new();
    let stage = install.stage("gcode");
    let receipt = receipt();
    let mut settled = Vec::new();
    let report = swap_with(
        install.request(&[member(&stage, &receipt)]),
        |name, _| {
            settled.push(name.to_owned());
            Ok(())
        },
        rename,
        |_, _, _| Err(io::Error::other("injected receipt write failure")),
    );

    assert_eq!(report.promoted, ["gcode"]);
    assert!(report.failure.is_none(), "{report:?}");
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("injected receipt write failure")),
        "{report:?}"
    );
    assert_eq!(settled, ["gcode"]);
    assert_eq!(fs::read(install.binary("gcode")).unwrap(), b"signed");
    assert!(!install.receipt("gcode").exists());
    assert_eq!(
        install.state()["installed"]["gcode"]["source_commit"],
        "fixture-commit"
    );
}

#[test]
fn reports_failed_rename_and_failed_receipt_restore_together() {
    let install = Install::new();
    let stage = install.stage("gcode");
    let receipt = receipt();
    let report = swap_with(
        install.request(&[member(&stage, &receipt)]),
        |_, _| panic!("failed rename must not settle"),
        |_, _| {
            fs::create_dir(install.receipt("gcode"))?;
            Err(io::Error::other("injected rename failure"))
        },
        write_release_identity,
    );

    assert!(
        matches!(report.failure, Some(SwapFailure::Swap { member: "gcode", ref cause }) if cause.to_string().contains("injected rename failure") && cause.to_string().contains("outgoing release receipt")),
        "{report:?}"
    );
    assert!(report.promoted.is_empty());
    assert_eq!(fs::read(install.binary("gcode")).unwrap(), b"outgoing");
}

#[test]
fn partial_swap_with_successful_settlement_keeps_the_swap_failure() {
    let install = Install::new();
    let code = install.stage("gcode");
    let daemon = install.stage("gdaemon");
    let hook = install.stage("ghook");
    let receipt = receipt();
    fs::remove_file(hook.path()).unwrap();
    let mut settled = Vec::new();
    let report = swap_staged(
        install.request(&[
            member(&hook, &receipt),
            member(&daemon, &receipt),
            member(&code, &receipt),
        ]),
        |name, _| {
            settled.push(name.to_owned());
            Ok(())
        },
    );

    assert_eq!(report.promoted, ["gcode", "gdaemon"]);
    assert_eq!(settled, ["gcode", "gdaemon"]);
    assert!(
        matches!(report.failure, Some(SwapFailure::Swap { member: "ghook", ref cause }) if cause.kind() == io::ErrorKind::NotFound),
        "{report:?}"
    );
    assert_eq!(
        fs::read(install.receipt("ghook")).unwrap(),
        OUTGOING_RECEIPT
    );
    assert!(install.state()["installed"].get("ghook").is_none());
}

#[test]
fn partial_swap_settles_in_order_and_records_all_swaps_even_if_settlement_interrupts() {
    let install = Install::new();
    let code = install.stage("gcode");
    let daemon = install.stage("gdaemon");
    let hook = install.stage("ghook");
    let receipt = receipt();
    let mut settled = Vec::new();
    let report = swap_with(
        install.request(&[
            member(&code, &receipt),
            member(&daemon, &receipt),
            member(&hook, &receipt),
        ]),
        |name, _| {
            settled.push(name.to_owned());
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "injected settlement interrupt",
            ))
        },
        |from, to| {
            if to.file_name() == Some(native_bin_name("ghook").as_ref()) {
                return Err(io::Error::other("injected third rename failure"));
            }
            rename(from, to)
        },
        write_release_identity,
    );

    assert_eq!(report.promoted, ["gcode", "gdaemon"]);
    assert!(
        matches!(report.failure, Some(SwapFailure::Settlement { ref unsettled, ref cause, earlier_swap: Some(("ghook", ref earlier)) }) if unsettled == &["gcode", "gdaemon"] && cause.kind() == io::ErrorKind::Interrupted && earlier.to_string().contains("injected third rename failure")),
        "{report:?}"
    );
    assert_eq!(settled, ["gcode"]);
    assert_eq!(fs::read(install.binary("gcode")).unwrap(), b"signed");
    assert_eq!(fs::read(install.binary("gdaemon")).unwrap(), b"signed");
    assert_eq!(fs::read(install.binary("ghook")).unwrap(), b"outgoing");
    assert_eq!(
        fs::read(install.receipt("ghook")).unwrap(),
        OUTGOING_RECEIPT
    );
    let state = install.state();
    assert_eq!(
        state["installed"]["gcode"]["source_commit"],
        "fixture-commit"
    );
    assert_eq!(
        state["installed"]["gdaemon"]["source_commit"],
        "fixture-commit"
    );
    assert!(state["installed"].get("ghook").is_none());
}

#[test]
fn release_receipt_mismatch_refuses_the_entire_set_before_mutation() {
    let install = Install::new();
    let code = install.stage("gcode");
    let daemon = install.stage("gdaemon");
    let correct = receipt();
    let different_version = ReleaseIdentity {
        version: "1.2.4".into(),
        ..receipt()
    };
    let different_artifact = ReleaseIdentity {
        artifact_sha256: "a".repeat(64),
        ..receipt()
    };

    for mismatch in [&different_version, &different_artifact] {
        let report = swap_staged(
            install.request(&[member(&code, &correct), member(&daemon, mismatch)]),
            |_, _| panic!("invalid release receipt must not settle"),
        );
        assert!(
            matches!(report.failure, Some(SwapFailure::Preparation(ref cause)) if cause.kind() == io::ErrorKind::InvalidInput),
            "{report:?}"
        );
        assert!(report.promoted.is_empty());
        assert!(!install.bin.join("generations").exists());
        for name in ["gcode", "gdaemon"] {
            assert_eq!(fs::read(install.binary(name)).unwrap(), b"outgoing");
            assert_eq!(fs::read(install.receipt(name)).unwrap(), OUTGOING_RECEIPT);
        }
    }
}

#[test]
fn settlement_unwind_records_installed_members() {
    let install = Install::new();
    let stage = install.stage("gcode");
    let receipt = receipt();
    let result = std::panic::catch_unwind(|| {
        swap_staged(install.request(&[member(&stage, &receipt)]), |_, _| {
            panic!("injected settlement unwind")
        })
    });

    assert!(result.is_err());
    assert_eq!(fs::read(install.binary("gcode")).unwrap(), b"signed");
    assert_eq!(
        install.state()["installed"]["gcode"]["source_commit"],
        "fixture-commit"
    );
}

#[cfg(unix)]
fn stage_companion(install: &Install, name: &str) -> (StagedCandidate, ReleaseIdentity) {
    use super::super::stage::{ComponentStageRequest, stage_component_with};

    let source = install.root.path().join(name);
    fs::write(&source, b"unsigned").unwrap();
    fs::write(install.binary(name), b"outgoing").unwrap();
    let identity = ReleaseIdentity {
        version: VERSION.into(),
        source_identity: "fixture-source".into(),
        artifact_sha256: super::super::release::file_digest(&source).unwrap(),
    };
    let staged = stage_component_with(
        ComponentStageRequest {
            member: name,
            source: &source,
            bin_dir: &install.bin,
            identity: &identity,
        },
        |path| fs::write(path, b"signed").map_err(|error| error.to_string()),
        |_| Some(VERSION.into()),
    )
    .unwrap();
    (staged, identity)
}

#[cfg(unix)]
fn companion_request<'a>(
    install: &'a Install,
    staged: &'a StagedCandidate,
) -> ComponentSwapRequest<'a> {
    ComponentSwapRequest {
        bin_dir: &install.bin,
        staged,
        hold_token: None,
        source_commit: Some("fixture-commit"),
    }
}

#[test]
#[cfg(unix)]
fn companion_swap_uses_signed_inode_and_records_unsigned_receipt() {
    use std::os::unix::fs::MetadataExt;

    for name in ["gclient", "gmcp", "gterm"] {
        let install = Install::new();
        let (staged, identity) = stage_companion(&install, name);
        let staged_inode = fs::metadata(staged.path()).unwrap().ino();
        let outgoing = fs::File::open(install.binary(name)).unwrap();
        let report = swap_component_with(companion_request(&install, &staged), |_| {
            Some("1.2.2".into())
        });

        assert_eq!(report.promoted, [name], "{report:?}");
        assert!(report.failure.is_none(), "{report:?}");
        assert_eq!(fs::read(install.binary(name)).unwrap(), b"signed");
        assert!(!install.binary("gobby").exists());
        assert_eq!(
            fs::metadata(install.binary(name)).unwrap().ino(),
            staged_inode
        );
        assert_ne!(outgoing.metadata().unwrap().ino(), staged_inode);
        let current: Value =
            serde_json::from_slice(&fs::read(install.receipt(name)).unwrap()).unwrap();
        assert_eq!(current, serde_json::to_value(identity).unwrap());
        let state = install.state();
        assert_eq!(state["installed"][name]["source_commit"], "fixture-commit");
        assert_eq!(
            state["installed"][name]["sha256"],
            super::super::release::file_digest(&install.binary(name)).unwrap()
        );
    }
}

#[test]
#[cfg(unix)]
fn client_swap_refreshes_the_activated_alias() {
    use std::os::unix::fs::MetadataExt;

    let install = Install::new();
    let (staged, identity) = stage_companion(&install, "gclient");
    let alias = install.binary("gobby");
    let stamp = install.bin.join(".gobby-source-sha256");
    fs::write(&alias, b"outgoing alias").unwrap();
    fs::write(&stamp, format!("{}\n", "a".repeat(64))).unwrap();
    let outgoing = fs::File::open(&alias).unwrap();

    let report = swap_component_with(companion_request(&install, &staged), |_| {
        Some("1.2.2".into())
    });

    assert_eq!(report.promoted, ["gclient"], "{report:?}");
    assert!(report.failure.is_none(), "{report:?}");
    assert_eq!(fs::read(&alias).unwrap(), b"signed");
    assert_ne!(
        fs::metadata(&alias).unwrap().ino(),
        outgoing.metadata().unwrap().ino()
    );
    assert_eq!(
        fs::read_to_string(stamp).unwrap().trim(),
        identity.artifact_sha256
    );
}

#[test]
#[cfg(unix)]
fn client_alias_freshness_checks_bytes_and_file_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let install = Install::new();
    let (staged, identity) = stage_companion(&install, "gclient");
    let artifact_sha256 = &identity.artifact_sha256;
    let alias = install.binary("gobby");
    let client = install.binary("gclient");
    let stamp = install.bin.join(".gobby-source-sha256");
    fs::write(&client, b"signed").unwrap();
    fs::write(&alias, b"replacement").unwrap();
    for path in [&alias, &client] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(&stamp, format!("{artifact_sha256}\n")).unwrap();

    assert!(!client_alias_matches_source(&install.bin, artifact_sha256));

    let report = swap_component_with(companion_request(&install, &staged), |_| {
        Some("1.2.2".into())
    });
    assert_eq!(report.promoted, ["gclient"], "{report:?}");
    assert!(report.failure.is_none(), "{report:?}");
    assert_eq!(fs::read(&alias).unwrap(), b"signed");
    assert!(client_alias_matches_source(&install.bin, artifact_sha256));

    fs::remove_file(&alias).unwrap();
    fs::write(&alias, b"signed").unwrap();
    fs::set_permissions(&alias, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!client_alias_matches_source(&install.bin, artifact_sha256));

    fs::set_permissions(&alias, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(!client_alias_matches_source(&install.bin, artifact_sha256));

    fs::set_permissions(&alias, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&stamp, fs::Permissions::from_mode(0o666)).unwrap();
    assert!(!client_alias_matches_source(&install.bin, artifact_sha256));
}

#[test]
#[cfg(unix)]
fn client_swap_rejects_a_symlink_at_the_activation_stamp() {
    use std::os::unix::fs::symlink;

    let install = Install::new();
    let (staged, _) = stage_companion(&install, "gclient");
    let stamp = install.bin.join(".gobby-source-sha256");
    symlink("missing-source-stamp", &stamp).unwrap();

    let report = swap_component_with(companion_request(&install, &staged), |_| {
        Some("1.2.2".into())
    });

    assert!(report.failure.is_some(), "{report:?}");
    assert!(report.promoted.is_empty(), "{report:?}");
    assert_eq!(fs::read(install.binary("gclient")).unwrap(), b"outgoing");
}

#[test]
#[cfg(unix)]
fn client_swap_rejects_a_malformed_activation_digest_before_swapping() {
    // Only a bounded read refuses this one: its digest is valid once trimmed.
    let oversized = format!("{}{}", "a".repeat(64), "\n".repeat(4096));
    for malformed in [String::new(), "a".repeat(63), "z".repeat(64), oversized] {
        let install = Install::new();
        let (staged, _) = stage_companion(&install, "gclient");
        let alias = install.binary("gobby");
        let stamp = install.bin.join(".gobby-source-sha256");
        fs::write(&alias, b"outgoing alias").unwrap();
        fs::write(&stamp, &malformed).unwrap();

        let report = swap_component_with(companion_request(&install, &staged), |_| {
            Some("1.2.2".into())
        });

        assert!(report.failure.is_some(), "{report:?}");
        assert!(report.promoted.is_empty(), "{report:?}");
        assert_eq!(fs::read(install.binary("gclient")).unwrap(), b"outgoing");
        assert_eq!(fs::read(&alias).unwrap(), b"outgoing alias");
        assert_eq!(fs::read_to_string(&stamp).unwrap(), malformed);
    }
}

#[test]
#[cfg(unix)]
fn companion_swap_refuses_coherent_member_before_probing() {
    let install = Install::new();
    let staged = install.stage("gcode");
    let report = swap_component_with(companion_request(&install, &staged), |_| {
        panic!("coherent stage must not be probed")
    });

    assert_companion_refusal(&install, "gcode", &report, "provide a staged companion");
}

#[test]
#[cfg(unix)]
fn companion_swap_refuses_changed_signed_bytes_before_probing() {
    let install = Install::new();
    let (staged, _) = stage_companion(&install, "gmcp");
    fs::write(staged.path(), b"changed after signing").unwrap();
    let report = swap_component_with(companion_request(&install, &staged), |_| {
        panic!("changed stage must not be probed")
    });

    assert_companion_refusal(&install, "gmcp", &report, "signed executable differs");
}

#[test]
#[cfg(unix)]
fn companion_swap_refuses_symlink_replacing_stage_before_probing() {
    let install = Install::new();
    let (staged, _) = stage_companion(&install, "gmcp");
    let target = install.root.path().join("same-signed-bytes");
    fs::write(&target, b"signed").unwrap();
    fs::remove_file(staged.path()).unwrap();
    std::os::unix::fs::symlink(&target, staged.path()).unwrap();
    let report = swap_component_with(companion_request(&install, &staged), |_| {
        panic!("symlink stage must not be probed")
    });

    assert_companion_refusal(&install, "gmcp", &report, "symbolic links");
    assert_eq!(fs::read(target).unwrap(), b"signed");
}

#[test]
#[cfg(unix)]
fn companion_swap_rechecks_hold_and_burn_before_retention() {
    let install = Install::new();
    let (staged, _) = stage_companion(&install, "gterm");
    fs::create_dir(install.bin.join("generations")).unwrap();
    for (state, message, hold_token) in [
        (
            json!({"hold": {"token": "required", "expires_at": "2999-01-01T00:00:00Z", "first_seq": 1}}),
            "held",
            None,
        ),
        (
            json!({"hold": {"token": "required", "expires_at": "2999-01-01T00:00:00Z", "first_seq": 1}}),
            "held",
            Some("wrong-secret"),
        ),
        (json!({"burned": {"gterm": {VERSION: {}}}}), "burned", None),
    ] {
        let bytes = serde_json::to_vec(&state).unwrap();
        fs::write(install.state_path(), &bytes).unwrap();
        let request = ComponentSwapRequest {
            hold_token,
            ..companion_request(&install, &staged)
        };
        let report = swap_component_with(request, |_| {
            panic!("hold and burn must refuse before probing")
        });

        assert_companion_refusal(&install, "gterm", &report, message);
        assert!(!format!("{report:?}").contains("wrong-secret"));
        assert_eq!(fs::read(install.state_path()).unwrap(), bytes);
    }
}

#[test]
#[cfg(unix)]
fn companion_swap_rechecks_same_version_source_before_retention() {
    let install = Install::new();
    let (staged, _) = stage_companion(&install, "gclient");
    let previous = json!({"version": VERSION, "source_identity": "other-source"});
    let previous = serde_json::to_vec(&previous).unwrap();
    fs::write(install.receipt("gclient"), &previous).unwrap();
    let report = swap_component_with(companion_request(&install, &staged), |_| {
        Some(VERSION.into())
    });

    assert_companion_refusal(&install, "gclient", &report, "changed or unverified source");
    assert_eq!(fs::read(install.receipt("gclient")).unwrap(), previous);
}

#[test]
#[cfg(unix)]
fn companion_swap_matches_legacy_stamp_to_unsigned_bytes() {
    let install = Install::new();
    let (staged, identity) = stage_companion(&install, "gmcp");
    fs::write(
        install.bin.join(".gmcp-source-sha256"),
        &identity.artifact_sha256,
    )
    .unwrap();
    let report = swap_component_with(companion_request(&install, &staged), |_| {
        Some(VERSION.into())
    });

    assert_eq!(report.promoted, ["gmcp"], "{report:?}");
    let current: Value =
        serde_json::from_slice(&fs::read(install.receipt("gmcp")).unwrap()).unwrap();
    assert_eq!(current["artifact_sha256"], identity.artifact_sha256);
    assert_eq!(
        current["source_identity"],
        format!("artifact:{}", identity.artifact_sha256)
    );
}

#[test]
#[cfg(unix)]
fn companion_swap_settles_version_and_unsigned_source_stamps_by_new_inode() {
    use std::os::unix::fs::MetadataExt;

    for name in ["gclient", "gmcp", "gterm"] {
        let install = Install::new();
        let (staged, identity) = stage_companion(&install, name);
        let version_stamp = install.bin.join(format!(".{name}-version"));
        fs::write(&version_stamp, b"1.2.2\n").unwrap();
        let outgoing_stamp = fs::File::open(&version_stamp).unwrap();
        let report = swap_component_with(companion_request(&install, &staged), |_| {
            Some("1.2.2".into())
        });

        assert_eq!(report.promoted, [name], "{report:?}");
        assert!(report.failure.is_none(), "{report:?}");
        assert_eq!(
            fs::read(&version_stamp).unwrap(),
            format!("{VERSION}\n").as_bytes()
        );
        assert_eq!(
            fs::read(install.bin.join(format!(".{name}-source-sha256"))).unwrap(),
            format!("{}\n", identity.artifact_sha256).as_bytes()
        );
        assert_ne!(
            fs::metadata(&version_stamp).unwrap().ino(),
            outgoing_stamp.metadata().unwrap().ino()
        );
    }
}

#[test]
#[cfg(unix)]
fn companion_settlement_failure_keeps_promoted_member_and_still_records() {
    let install = Install::new();
    let (staged, identity) = stage_companion(&install, "gterm");
    let blocked = install.bin.join(".gterm-version");
    fs::create_dir(&blocked).unwrap();
    fs::write(blocked.join("occupied"), b"").unwrap();
    let report = swap_component_with(companion_request(&install, &staged), |_| {
        Some("1.2.2".into())
    });

    assert_eq!(report.promoted, ["gterm"], "{report:?}");
    assert!(
        matches!(
            &report.failure,
            Some(SwapFailure::Settlement { unsettled, earlier_swap: None, .. })
                if unsettled == &["gterm"]
        ),
        "{report:?}"
    );
    assert!(
        report
            .failure
            .as_ref()
            .is_some_and(|failure| failure.to_string().contains("stamps unsettled for gterm")),
        "{report:?}"
    );
    assert_eq!(fs::read(install.binary("gterm")).unwrap(), b"signed");
    assert_eq!(
        fs::read(install.bin.join(".gterm-source-sha256")).unwrap(),
        format!("{}\n", identity.artifact_sha256).as_bytes()
    );
    let current: Value =
        serde_json::from_slice(&fs::read(install.receipt("gterm")).unwrap()).unwrap();
    assert_eq!(current, serde_json::to_value(identity).unwrap());
    let state = install.state();
    assert_eq!(
        state["installed"]["gterm"]["source_commit"],
        "fixture-commit"
    );
    assert_eq!(
        state["installed"]["gterm"]["sha256"],
        super::super::release::file_digest(&install.binary("gterm")).unwrap()
    );
}

#[cfg(unix)]
fn entries(directory: &Path) -> Vec<std::ffi::OsString> {
    let mut names: Vec<_> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    names
}

#[test]
#[cfg(unix)]
fn companion_stage_refuses_missing_bin_dir_before_writing() {
    let install = Install::new();
    let bin_dir = install.root.path().join("absent");

    let error = refused_stage(&install, &bin_dir);

    assert!(error.contains("bin directory does not exist"), "{error}");
    assert!(!bin_dir.exists());
}

#[test]
#[cfg(unix)]
fn companion_stage_refuses_untrusted_ancestor_before_writing() {
    use std::os::unix::fs::PermissionsExt;

    let install = Install::new();
    fs::set_permissions(install.root.path(), fs::Permissions::from_mode(0o777)).unwrap();

    let error = refused_stage(&install, &install.bin);

    assert!(error.contains("writable only by its owner"), "{error}");
    assert!(
        entries(&install.bin).is_empty(),
        "{:?}",
        entries(&install.bin)
    );
}

#[cfg(unix)]
fn refused_stage(install: &Install, bin_dir: &Path) -> String {
    use super::super::stage::{ComponentStageRequest, stage_component_with};

    let source = install.root.path().join("gterm");
    fs::write(&source, b"unsigned").unwrap();
    let identity = ReleaseIdentity {
        version: VERSION.into(),
        source_identity: "fixture-source".into(),
        artifact_sha256: super::super::release::file_digest(&source).unwrap(),
    };
    stage_component_with(
        ComponentStageRequest {
            member: "gterm",
            source: &source,
            bin_dir,
            identity: &identity,
        },
        |path| fs::write(path, b"signed").map_err(|error| error.to_string()),
        |_| Some(VERSION.into()),
    )
    .expect_err("an untrusted bin dir must refuse staging")
}

#[test]
#[cfg(unix)]
fn companion_swap_refuses_untrusted_ancestor_before_lock_or_generation() {
    use std::os::unix::fs::PermissionsExt;

    let install = Install::new();
    let (staged, _) = stage_companion(&install, "gmcp");
    let before = entries(&install.bin);
    fs::set_permissions(install.root.path(), fs::Permissions::from_mode(0o777)).unwrap();
    let report = swap_component_with(companion_request(&install, &staged), |_| {
        Some("1.2.2".into())
    });

    assert_companion_refusal(&install, "gmcp", &report, "writable only by its owner");
    assert_eq!(entries(&install.bin), before);
}

#[test]
#[cfg(unix)]
fn workspace_swap_refuses_untrusted_ancestor_before_lock_or_generation() {
    use std::os::unix::fs::PermissionsExt;

    let install = Install::new();
    let stage = install.stage("gcode");
    let receipt = receipt();
    let before = entries(&install.bin);
    fs::set_permissions(install.root.path(), fs::Permissions::from_mode(0o777)).unwrap();
    let report = swap_staged(install.request(&[member(&stage, &receipt)]), |_, _| Ok(()));

    assert!(report.promoted.is_empty(), "{report:?}");
    assert!(
        report
            .failure
            .as_ref()
            .is_some_and(|failure| failure.to_string().contains("writable only by its owner")),
        "{report:?}"
    );
    assert_eq!(fs::read(install.binary("gcode")).unwrap(), b"outgoing");
    assert_eq!(
        fs::read(install.receipt("gcode")).unwrap(),
        OUTGOING_RECEIPT
    );
    assert_eq!(entries(&install.bin), before);
}

#[cfg(unix)]
fn assert_companion_refusal(install: &Install, name: &str, report: &SwapReport, reason: &str) {
    assert!(report.promoted.is_empty(), "{report:?}");
    assert!(
        report
            .failure
            .as_ref()
            .is_some_and(|failure| failure.to_string().contains(reason)),
        "{report:?}"
    );
    assert_eq!(fs::read(install.binary(name)).unwrap(), b"outgoing");
    for stamp in [format!(".{name}-version"), format!(".{name}-source-sha256")] {
        assert!(
            !install.bin.join(&stamp).exists(),
            "{stamp} written before admission"
        );
    }
    if let Ok(mut entries) = fs::read_dir(install.bin.join("generations")) {
        assert!(entries.all(|entry| !entry.unwrap().file_type().unwrap().is_dir()));
    }
}

/// No private install link stays beside the installed set.
fn install_links(bin_dir: &Path) -> Vec<String> {
    fs::read_dir(bin_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains("-install-"))
        .collect()
}

/// Install links the staged copy into place and renames the link: the staged path stays a
/// second name of the installed inode, so a deferred exec scan of a probed stage still finds it.
#[test]
#[cfg(unix)]
fn install_keeps_the_staged_path_as_a_link_to_the_installed_inode() {
    use std::os::unix::fs::MetadataExt;

    let install = Install::new();
    let stage = install.stage("ghook");
    let staged_path = stage.path().to_path_buf();
    let receipt = receipt();
    let outgoing = fs::File::open(install.binary("ghook")).unwrap();
    let report = swap_staged(install.request(&[member(&stage, &receipt)]), |_, _| Ok(()));

    assert!(report.failure.is_none(), "{report:?}");
    assert!(
        fs::symlink_metadata(&staged_path).is_ok(),
        "install must keep the staged path"
    );
    let staged = fs::symlink_metadata(&staged_path).unwrap();
    let installed = fs::symlink_metadata(install.binary("ghook")).unwrap();
    assert_eq!(
        (staged.dev(), staged.ino()),
        (installed.dev(), installed.ino())
    );
    assert_eq!(installed.nlink(), 2);
    assert_ne!(outgoing.metadata().unwrap().ino(), installed.ino());
    assert_eq!(fs::read(install.binary("ghook")).unwrap(), b"signed");
    assert!(install_links(&install.bin).is_empty());
}

/// A failed rename removes the private install link and leaves the stage and the outgoing
/// binary as they were.
#[test]
#[cfg(unix)]
fn failed_install_rename_removes_its_link_and_keeps_the_stage() {
    let install = Install::new();
    let stage = install.stage("ghook");
    let receipt = receipt();
    let report = swap_with(
        install.request(&[member(&stage, &receipt)]),
        |_, _| panic!("failed rename must not settle"),
        |from, _| {
            assert_ne!(from, stage.path(), "the stage itself must never be renamed");
            assert_eq!(fs::read(from)?, b"signed");
            Err(io::Error::other("injected rename failure"))
        },
        |_, _, _| panic!("failed rename must not write a fresh receipt"),
    );

    assert!(
        matches!(
            report.failure,
            Some(SwapFailure::Swap {
                member: "ghook",
                ..
            })
        ),
        "{report:?}"
    );
    assert!(install_links(&install.bin).is_empty());
    assert_eq!(fs::read(stage.path()).unwrap(), b"signed");
    assert_eq!(fs::read(install.binary("ghook")).unwrap(), b"outgoing");
}

#[test]
#[cfg(unix)]
fn companion_install_keeps_its_probed_stage_path_alive() {
    use std::os::unix::fs::MetadataExt;

    let install = Install::new();
    let (staged, _) = stage_companion(&install, "gterm");
    let staged_path = staged.path().to_path_buf();
    let report = swap_component_with(companion_request(&install, &staged), |_| {
        Some("1.2.2".into())
    });

    assert!(report.failure.is_none(), "{report:?}");
    assert!(
        fs::symlink_metadata(&staged_path).is_ok(),
        "companion install must keep its probed stage path"
    );
    let kept = fs::symlink_metadata(&staged_path).unwrap();
    let installed = fs::symlink_metadata(install.binary("gterm")).unwrap();
    assert_eq!((kept.dev(), kept.ino()), (installed.dev(), installed.ino()));
    assert!(install_links(&install.bin).is_empty());
    drop(staged);
    assert!(
        staged_path.exists(),
        "a probed companion stage is kept for the sweep"
    );
}
