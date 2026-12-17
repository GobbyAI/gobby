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
