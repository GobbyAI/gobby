use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::super::stage::{StageRequest, StagedCandidate, stage_with};
use super::super::swap::{SwapFailure, SwapMember};
use super::*;
use crate::installed_set::{IDENTITY_STAMP_NAME, SET_MEMBERS, native_bin_name, validate_identity};

const VERSION: &str = "1.2.3";
const RUNTIME_STAMP_NAME: &str = ".ghook-runtime.json";
const RUNTIME: &[u8] =
    b"{\"ghook_version\":\"1.2.3\", \"schema_version\":1, \"response_capability\":true}\n";
const SCHEMA: &[u8] = b"{\"assets_root_hash\":\"root\",\"baseline_checksum\":\"base\",\"baseline_version\":1,\"latest_checksum\":\"latest\",\"latest_version\":2,\"runner_protocol\":3}\n";

struct Install {
    root: TempDir,
    bin: PathBuf,
    identity: Identity,
}

impl Install {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        fs::write(bin.join(IDENTITY_STAMP_NAME), b"old schema").unwrap();
        fs::write(bin.join(RUNTIME_STAMP_NAME), b"old runtime").unwrap();
        let identity = validate_identity(&serde_json::from_slice(SCHEMA).unwrap()).unwrap();
        Self {
            root,
            bin,
            identity,
        }
    }

    fn stage_set(&self) -> [StagedCandidate; 3] {
        SET_MEMBERS.map(|member| {
            let name = native_bin_name(member);
            let source = self.root.path().join(&name);
            fs::write(&source, b"unsigned").unwrap();
            fs::write(self.bin.join(name), b"outgoing").unwrap();
            stage_with(
                StageRequest {
                    member,
                    source: &source,
                    bin_dir: &self.bin,
                    version: VERSION,
                    allow_unstamped_ghook: false,
                },
                |path| fs::write(path, b"signed").map_err(|error| error.to_string()),
                |_| Ok((0, RUNTIME.to_vec())),
                |_| Ok(()),
            )
            .unwrap()
        })
    }

    fn request<'a>(
        &'a self,
        members: &'a [SwapMember<'a>],
        metadata: Option<&'a WorkspaceMetadata<'a>>,
    ) -> WorkspaceRequest<'a> {
        WorkspaceRequest {
            swap: SwapRequest {
                bin_dir: &self.bin,
                members,
                hold_token: None,
            },
            identity: &self.identity,
            metadata,
        }
    }

    fn version_stamp(&self, name: &str) -> PathBuf {
        self.bin.join(format!(".{name}-version"))
    }

    fn install_stamp(&self, name: &str) -> PathBuf {
        self.bin.join(format!(".{name}-install.json"))
    }

    fn provenance(&self) -> Value {
        let bytes = fs::read(self.bin.join("generations/state.json")).unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()["installed"].clone()
    }

    fn assert_outgoing(&self) {
        for member in SET_MEMBERS {
            assert_eq!(
                fs::read(self.bin.join(native_bin_name(member))).unwrap(),
                b"outgoing"
            );
            assert!(!self.version_stamp(member).exists());
            assert!(!self.install_stamp(member).exists());
        }
        assert_eq!(
            fs::read(self.bin.join(IDENTITY_STAMP_NAME)).unwrap(),
            b"old schema"
        );
        assert_eq!(
            fs::read(self.bin.join(RUNTIME_STAMP_NAME)).unwrap(),
            b"old runtime"
        );
    }
}

fn members(stages: &[StagedCandidate]) -> Vec<SwapMember<'_>> {
    stages
        .iter()
        .map(|staged| SwapMember {
            staged,
            receipt: None,
            source_commit: Some("test-source"),
        })
        .collect()
}

fn metadata() -> WorkspaceMetadata<'static> {
    WorkspaceMetadata {
        install_method: "workspace",
        target: "test-target",
    }
}

fn version_probe(_: &Path) -> Option<String> {
    Some(VERSION.into())
}

#[cfg(unix)]
#[test]
fn workspace_release_rechecks_every_member_before_replacing_any() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    use super::super::release::{ReleaseIdentity, check_binary_release, write_release_identity};

    for changed_member in [None, Some("ghook"), Some("gcode")] {
        let install = Install::new();
        let stages = install.stage_set();
        let receipts: [ReleaseIdentity; 3] = std::array::from_fn(|index| {
            let name = SET_MEMBERS[index];
            let installed = install.bin.join(native_bin_name(name));
            fs::remove_file(&installed).unwrap();
            let receipt = check_binary_release(
                name,
                &install.root.path().join(native_bin_name(name)),
                &install.bin,
                true,
                Some("workspace:original"),
                version_probe,
                |_, _| false,
            )
            .unwrap();
            fs::write(&installed, format!("#!/bin/sh\necho '{name} {VERSION}'\n")).unwrap();
            fs::set_permissions(&installed, fs::Permissions::from_mode(0o700)).unwrap();
            write_release_identity(&install.bin, name, &receipt).unwrap();
            check_binary_release(
                name,
                &install.root.path().join(native_bin_name(name)),
                &install.bin,
                true,
                Some("workspace:original"),
                version_probe,
                |_, _| false,
            )
            .expect("preflight accepts the installed same-version receipt")
        });
        let members: Vec<_> = stages
            .iter()
            .zip(&receipts)
            .map(|(staged, receipt)| SwapMember {
                staged,
                receipt: Some(receipt),
                source_commit: None,
            })
            .collect();
        if let Some(name) = changed_member {
            let index = SET_MEMBERS
                .iter()
                .position(|member| *member == name)
                .unwrap();
            let original = &receipts[index];
            let changed = ReleaseIdentity {
                artifact_sha256: original.artifact_sha256.clone(),
                source_identity: "workspace:changed-after-admission".into(),
                version: original.version.clone(),
            };
            write_release_identity(&install.bin, name, &changed).unwrap();
        }
        let snapshot = || {
            SET_MEMBERS
                .into_iter()
                .flat_map(|name| {
                    [
                        native_bin_name(name),
                        format!(".{name}-release-identity.json"),
                    ]
                })
                .chain([
                    IDENTITY_STAMP_NAME.to_owned(),
                    RUNTIME_STAMP_NAME.to_owned(),
                ])
                .map(|name| {
                    let path = install.bin.join(name);
                    (fs::metadata(&path).unwrap().ino(), fs::read(path).unwrap())
                })
                .collect::<Vec<_>>()
        };
        let before = snapshot();
        let report =
            promote_staged_workspace(install.request(&members, None), |_| Ok(()), || Ok(()));

        if let Some(name) = changed_member {
            assert!(
                matches!(report.failure, Some(SwapFailure::Swap { member, ref cause })
                    if member == name && cause.to_string().contains("changed or unverified source under installed version")),
                "expected a changed-source refusal for {name}, got {report:?}"
            );
            assert!(report.promoted.is_empty());
            assert_eq!(snapshot(), before, "refused set must preserve every file");
        } else {
            assert!(
                report.failure.is_none(),
                "same-source promotion: {report:?}"
            );
            assert_eq!(report.promoted, SET_MEMBERS);
            for (index, name) in SET_MEMBERS.into_iter().enumerate() {
                let installed = install.bin.join(native_bin_name(name));
                assert_ne!(fs::metadata(&installed).unwrap().ino(), before[2 * index].0);
                assert_eq!(fs::read(installed).unwrap(), b"signed");
            }
        }
    }
}

#[test]
fn full_set_serializes_stamps_in_order_and_runs_hook_last() {
    let install = Install::new();
    let stages = install.stage_set();
    let members = members(&stages);
    let mut probes = Vec::new();
    let mut settled = Vec::new();
    let mut after = false;
    let report = promote_with_probe(
        install.request(&members, Some(&metadata())),
        |path| {
            install.assert_outgoing();
            assert_eq!(fs::read(path).unwrap(), b"signed");
            let name = path.file_name().unwrap().to_string_lossy();
            let version = if name == native_bin_name("gcode") {
                "7.6.5"
            } else {
                VERSION
            };
            probes.push(name.into_owned());
            Some(version.into())
        },
        |name| {
            let version = if name == "gcode" { "7.6.5" } else { VERSION };
            let stamp = install.version_stamp(name);
            let sidecar = install.install_stamp(name);
            assert_eq!(fs::read_to_string(&stamp)?, format!("{version}\n"));
            let sidecar_text = fs::read_to_string(&sidecar)?;
            let value: Value = serde_json::from_str(&sidecar_text)?;
            let installed_at = value["installed_at"].as_str().unwrap();
            assert!(installed_at.ends_with("+00:00"));
            assert_eq!(
                value,
                json!({"install_method": "workspace", "install_source_url": null, "installed_at": installed_at, "installed_version": version, "target": "test-target"})
            );
            assert_eq!(
                sidecar_text,
                format!(
                    "{{\"install_method\": \"workspace\", \"install_source_url\": null, \"installed_at\": \"{installed_at}\", \"installed_version\": \"{version}\", \"target\": \"test-target\"}}\n"
                )
            );
            assert_eq!(
                fs::read(install.bin.join(IDENTITY_STAMP_NAME))?,
                b"old schema"
            );
            assert_eq!(
                fs::read(install.bin.join(RUNTIME_STAMP_NAME))?,
                b"old runtime"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(fs::metadata(stamp)?.permissions().mode() & 0o777, 0o644);
                assert_eq!(fs::metadata(sidecar)?.permissions().mode() & 0o777, 0o644);
            }
            settled.push(name.to_owned());
            Ok(())
        },
        || {
            assert_eq!(fs::read(install.bin.join(IDENTITY_STAMP_NAME))?, SCHEMA);
            assert_eq!(fs::read(install.bin.join(RUNTIME_STAMP_NAME))?, RUNTIME);
            after = true;
            Ok(())
        },
    );

    assert_eq!(report.promoted, SET_MEMBERS);
    assert!(report.failure.is_none(), "{report:?}");
    assert_eq!(probes, SET_MEMBERS.map(native_bin_name));
    assert_eq!(settled, SET_MEMBERS);
    assert!(after);
    let installed = install.provenance();
    for name in SET_MEMBERS {
        assert_eq!(installed[name]["source_commit"], "test-source");
    }
}

#[test]
fn missing_staged_version_leaves_installed_binaries_and_stamps_untouched() {
    let install = Install::new();
    let stages = install.stage_set();
    let members = members(&stages);
    let report = promote_with_probe(
        install.request(&members, Some(&metadata())),
        |path| {
            if path.file_name() == stages[1].path().file_name() {
                None
            } else {
                version_probe(path)
            }
        },
        |_| panic!("missing staged version must not settle"),
        || panic!("missing staged version must not run after-swap"),
    );

    assert!(
        matches!(report.failure, Some(SwapFailure::Preparation(ref cause)) if cause.to_string().contains("gdaemon")),
        "{report:?}"
    );
    assert!(report.promoted.is_empty());
    install.assert_outgoing();
}

#[test]
fn partial_set_refuses_metadata_before_probing_or_swapping() {
    let install = Install::new();
    let stages = install.stage_set();
    let members = members(&stages[..1]);
    let report = promote_with_probe(
        install.request(&members, Some(&metadata())),
        |_| panic!("partial set with metadata must not probe"),
        |_| panic!("partial set with metadata must not settle"),
        || panic!("partial set with metadata must not run after-swap"),
    );

    assert!(
        matches!(report.failure, Some(SwapFailure::Preparation(ref cause)) if cause.to_string().contains("all three")),
        "{report:?}"
    );
    assert!(report.promoted.is_empty());
    install.assert_outgoing();
}

#[cfg(unix)]
#[test]
fn partial_installer_promotion_refuses_identity_changed_after_preflight() {
    use std::os::unix::fs::PermissionsExt;

    use super::super::release::{check_binary_release, write_release_identity};
    use super::super::require_installed_agreement;
    use super::promote_staged_install;

    let install = Install::new();
    let [gcode, _, _] = install.stage_set();
    let installed = install.bin.join(native_bin_name("gcode"));
    let source = install.root.path().join(native_bin_name("gcode"));
    fs::remove_file(&installed).unwrap();
    let receipt = check_binary_release(
        "gcode",
        &source,
        &install.bin,
        true,
        Some("workspace:original"),
        version_probe,
        |_, _| false,
    )
    .unwrap();
    let outgoing = format!("#!/bin/sh\necho 'gcode {VERSION}'\n");
    fs::write(&installed, &outgoing).unwrap();
    fs::set_permissions(&installed, fs::Permissions::from_mode(0o700)).unwrap();
    write_release_identity(&install.bin, "gcode", &receipt).unwrap();
    let receipt_path = install.bin.join(".gcode-release-identity.json");
    let outgoing_receipt = fs::read(&receipt_path).unwrap();

    let stamp = install.bin.join(IDENTITY_STAMP_NAME);
    fs::write(&stamp, SCHEMA).unwrap();
    require_installed_agreement(&[("gcode", install.identity.clone())], &install.bin)
        .expect("the candidate agrees with the preflight generation");

    let mut successor = install.identity.clone();
    successor.insert("latest_version".to_owned(), serde_json::json!(3));
    let successor = serde_json::to_vec(&successor).unwrap();
    {
        let _lock = super::super::generations::GenerationLock::acquire(&install.bin).unwrap();
        fs::write(&stamp, &successor).unwrap();
    }

    let members = [SwapMember {
        staged: &gcode,
        receipt: Some(&receipt),
        source_commit: None,
    }];
    let report = promote_staged_install(install.request(&members, None), |_| Ok(()), || Ok(()));

    let failure = report
        .failure
        .expect("the successor generation must be refused");
    assert!(
        failure.to_string().contains("gcode embedded identity"),
        "{failure}"
    );
    assert!(report.promoted.is_empty());
    assert_eq!(fs::read(installed).unwrap(), outgoing.as_bytes());
    assert_eq!(fs::read(receipt_path).unwrap(), outgoing_receipt);
    assert_eq!(fs::read(stamp).unwrap(), successor);
}

#[test]
fn request_with_ghook_only_refreshes_runtime_after_member_callback() {
    let install = Install::new();
    let stages = install.stage_set();
    let members = members(&stages[2..]);
    let runtime_path = install.bin.join(RUNTIME_STAMP_NAME);
    let mut after = false;
    let report = promote_with_probe(
        install.request(&members, None),
        |_| panic!("promotion without metadata must not probe versions"),
        |name| {
            assert_eq!(name, "ghook");
            fs::write(&runtime_path, b"written during settlement")
        },
        || {
            assert_eq!(fs::read(&runtime_path)?, RUNTIME);
            after = true;
            Ok(())
        },
    );

    assert_eq!(report.promoted, ["ghook"]);
    assert!(report.failure.is_none(), "{report:?}");
    assert_eq!(
        fs::read(install.bin.join(IDENTITY_STAMP_NAME)).unwrap(),
        b"old schema"
    );
    assert!(after);
}

#[test]
fn failed_member_sidecar_keeps_new_bytes_and_refreshes_ghook_runtime() {
    let install = Install::new();
    let stages = install.stage_set();
    let members = members(&stages);
    fs::create_dir(install.install_stamp("gcode")).unwrap();
    let report = promote_with_probe(
        install.request(&members, Some(&metadata())),
        version_probe,
        |_| panic!("a member is settled only after both metadata files"),
        || panic!("member metadata failed"),
    );

    assert_eq!(report.promoted, SET_MEMBERS);
    assert!(
        matches!(report.failure, Some(SwapFailure::Settlement { ref unsettled, .. }) if unsettled == &SET_MEMBERS),
        "{report:?}"
    );
    assert_eq!(
        fs::read_to_string(install.version_stamp("gcode")).unwrap(),
        format!("{VERSION}\n")
    );
    assert!(!install.version_stamp("gdaemon").exists());
    assert_eq!(
        fs::read(install.bin.join(IDENTITY_STAMP_NAME)).unwrap(),
        b"old schema"
    );
    assert_eq!(
        fs::read(install.bin.join(RUNTIME_STAMP_NAME)).unwrap(),
        RUNTIME
    );
    assert_eq!(
        install.provenance()["ghook"]["source_commit"],
        "test-source"
    );
}

#[test]
fn interrupted_partial_swap_skips_set_stamps_and_after_hook() {
    let install = Install::new();
    let stages = install.stage_set();
    fs::remove_file(stages[1].path()).unwrap();
    let members = members(&stages);
    let mut settled = Vec::new();
    let report = promote_with_probe(
        install.request(&members, None),
        |_| panic!("promotion without metadata must not probe versions"),
        |name| {
            settled.push(name.to_owned());
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "settlement interrupted",
            ))
        },
        || panic!("partial swap must not run after-swap"),
    );

    assert_eq!(report.promoted, ["gcode"]);
    assert!(
        matches!(report.failure, Some(SwapFailure::Settlement { ref cause, earlier_swap: Some(("gdaemon", _)), .. }) if cause.kind() == io::ErrorKind::Interrupted),
        "{report:?}"
    );
    assert_eq!(settled, ["gcode"]);
    assert_eq!(
        fs::read(install.bin.join(IDENTITY_STAMP_NAME)).unwrap(),
        b"old schema"
    );
    assert_eq!(
        fs::read(install.bin.join(RUNTIME_STAMP_NAME)).unwrap(),
        b"old runtime"
    );
    assert!(install.provenance().get("ghook").is_none());
}

#[test]
fn failed_schema_stamp_still_refreshes_runtime_and_reports_finalization() {
    let install = Install::new();
    let stages = install.stage_set();
    let members = members(&stages);
    let schema = install.bin.join(IDENTITY_STAMP_NAME);
    fs::remove_file(&schema).unwrap();
    fs::create_dir(&schema).unwrap();
    let report = promote_with_probe(
        install.request(&members, None),
        |_| panic!("promotion without metadata must not probe versions"),
        |_| Ok(()),
        || panic!("schema stamp failed"),
    );

    assert_eq!(report.promoted, SET_MEMBERS);
    assert!(
        matches!(report.failure, Some(SwapFailure::Finalization { ref cause, .. }) if cause.to_string().contains("schema")),
        "{report:?}"
    );
    assert_eq!(
        fs::read(install.bin.join(RUNTIME_STAMP_NAME)).unwrap(),
        RUNTIME
    );
    assert_eq!(
        install.provenance()["ghook"]["source_commit"],
        "test-source"
    );
}

#[test]
fn after_swap_failure_leaves_finished_stamps_and_provenance() {
    let install = Install::new();
    let stages = install.stage_set();
    let members = members(&stages);
    let report = promote_with_probe(
        install.request(&members, None),
        |_| panic!("promotion without metadata must not probe versions"),
        |_| Ok(()),
        || Err(io::Error::other("after-swap hook failed")),
    );

    assert_eq!(report.promoted, SET_MEMBERS);
    assert!(
        matches!(report.failure, Some(SwapFailure::Finalization { ref cause, .. }) if cause.to_string().contains("after-swap hook failed")),
        "{report:?}"
    );
    assert_eq!(
        fs::read(install.bin.join(IDENTITY_STAMP_NAME)).unwrap(),
        SCHEMA
    );
    assert_eq!(
        fs::read(install.bin.join(RUNTIME_STAMP_NAME)).unwrap(),
        RUNTIME
    );
    assert_eq!(
        install.provenance()["ghook"]["source_commit"],
        "test-source"
    );
}

#[cfg(unix)]
#[test]
fn refuses_staged_version_probe_after_executable_is_replaced_by_symlink() {
    let install = Install::new();
    let stages = install.stage_set();
    let outside = install.root.path().join("outside-stage");
    fs::write(&outside, b"untrusted").unwrap();
    fs::remove_file(stages[0].path()).unwrap();
    std::os::unix::fs::symlink(&outside, stages[0].path()).unwrap();
    let members = members(&stages);
    let report = promote_with_probe(
        install.request(&members, Some(&metadata())),
        |_| panic!("refused staged symlink must not be probed"),
        |_| panic!("refused staged symlink must not settle"),
        || panic!("refused staged symlink must not run after-swap"),
    );

    assert!(
        matches!(report.failure, Some(SwapFailure::Preparation(ref cause)) if cause.kind() == io::ErrorKind::InvalidInput),
        "{report:?}"
    );
    assert!(report.promoted.is_empty());
    install.assert_outgoing();
}

#[test]
fn settlement_unwind_refreshes_runtime_and_records_provenance() {
    let install = Install::new();
    let stages = install.stage_set();
    let members = members(&stages);
    let result = std::panic::catch_unwind(|| {
        promote_with_probe(
            install.request(&members, None),
            |_| panic!("promotion without metadata must not probe versions"),
            |_| panic!("injected settlement unwind"),
            || panic!("unwound settlement must not run after-swap"),
        )
    });

    assert!(result.is_err());
    assert_eq!(
        fs::read(install.bin.join(RUNTIME_STAMP_NAME)).unwrap(),
        RUNTIME
    );
    assert_eq!(
        fs::read(install.bin.join(IDENTITY_STAMP_NAME)).unwrap(),
        b"old schema"
    );
    assert_eq!(
        install.provenance()["ghook"]["source_commit"],
        "test-source"
    );
}

#[test]
fn runtime_stamp_failure_carries_the_earlier_settlement_failure() {
    let install = Install::new();
    let stages = install.stage_set();
    let members = members(&stages);
    let runtime = install.bin.join(RUNTIME_STAMP_NAME);
    fs::remove_file(&runtime).unwrap();
    fs::create_dir(&runtime).unwrap();
    let report = promote_with_probe(
        install.request(&members, None),
        |_| panic!("promotion without metadata must not probe versions"),
        |_| {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "member settlement interrupted",
            ))
        },
        || panic!("failed stamps must not run after-swap"),
    );

    assert_eq!(report.promoted, SET_MEMBERS);
    let Some(SwapFailure::Finalization {
        cause,
        earlier_settlement: Some(earlier),
    }) = report.failure
    else {
        panic!("expected both finalization and settlement failures: {report:?}");
    };
    assert!(cause.to_string().contains(RUNTIME_STAMP_NAME));
    assert!(
        matches!(*earlier, SwapFailure::Settlement { cause, .. } if cause.kind() == io::ErrorKind::Interrupted)
    );
    assert_eq!(
        install.provenance()["ghook"]["source_commit"],
        "test-source"
    );
}
