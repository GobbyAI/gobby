use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::super::stage::stage_checked_restore;
use super::super::{RestoreRequest, preflight_with_probe};
use super::*;
use crate::installed_set::promotion::generations::{hold_status, set_hold};
use crate::installed_set::promotion::release::file_digest;
use crate::installed_set::promotion::stage::{stage_component_with, stage_with};
use crate::installed_set::{IDENTITY_STAMP_NAME, native_bin_name};

const GENERATION: &str = "000001-20261217T130000Z";
const RESTORED: &str = "9.1.2";
const OUTGOING: &str = "9.2.0";

/// A fake binary's bytes; `version` reads the version back from them.
fn binary_bytes(name: &str, version: &str) -> String {
    format!("{name} {version}")
}

fn version(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    text.split_once(' ').map(|(_, version)| version.to_owned())
}

/// 2026-12-17T13:00:00.123456Z, the moment every test restores at.
fn moment() -> SystemTime {
    UNIX_EPOCH + Duration::new(1_797_512_400, 123_456_000)
}

struct Fixture {
    _root: TempDir,
    bin: PathBuf,
    retained: PathBuf,
    manifest: Value,
}

impl Fixture {
    /// A generation retaining `members` at the restored version, each installed at the outgoing one.
    fn new(members: &[&str]) -> Self {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        let retained = bin.join("generations").join(GENERATION);
        fs::create_dir_all(&retained).unwrap();
        let schema = json!({
            "runner_protocol": 1,
            "baseline_version": 1,
            "latest_version": 2,
            "baseline_checksum": "baseline",
            "latest_checksum": "retained",
            "assets_root_hash": "retained",
        });
        let mut manifest = json!({
            "format": 1,
            "id": GENERATION,
            "seq": 1,
            "created_at": "2026-12-17T13:00:00+00:00",
            "schema_identity": schema,
            "members": {},
        });
        for name in members {
            let binary = native_bin_name(name);
            let path = retained.join(&binary);
            fs::write(&path, binary_bytes(name, RESTORED)).unwrap();
            let version_file = format!(".{name}-version");
            fs::write(retained.join(&version_file), format!("{RESTORED}\n")).unwrap();
            manifest["members"][*name] = json!({
                "sha256": file_digest(&path).unwrap(),
                "version": RESTORED,
                "source_commit": format!("commit-{name}"),
                "files": [binary, version_file],
            });
            fs::write(bin.join(&binary), binary_bytes(name, OUTGOING)).unwrap();
        }
        fs::write(bin.join(IDENTITY_STAMP_NAME), schema.to_string()).unwrap();
        let fixture = Self {
            _root: root,
            bin,
            retained,
            manifest,
        };
        fixture.write_manifest();
        fixture
    }

    fn write_manifest(&self) {
        fs::write(
            self.retained.join("manifest.json"),
            self.manifest.to_string(),
        )
        .unwrap();
    }

    /// Retain `file` with `bytes` beside `member` and record it in the manifest.
    fn record(&mut self, member: &str, file: &str, bytes: &[u8]) {
        fs::write(self.retained.join(file), bytes).unwrap();
        self.manifest["members"][member]["files"]
            .as_array_mut()
            .unwrap()
            .push(json!(file));
        self.write_manifest();
    }

    fn install(&self, file: &str, bytes: &[u8]) {
        fs::write(self.bin.join(file), bytes).unwrap();
    }

    fn installed(&self, file: &str) -> Vec<u8> {
        fs::read(self.bin.join(file)).unwrap()
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.bin.join("generations/state.json")).unwrap()).unwrap()
    }

    fn restore(&self, names: &[&str]) -> io::Result<RestoreOutcome> {
        self.restore_with(names, None, |_| Ok(()), || Ok(()))
    }

    fn restore_with(
        &self,
        names: &[&str],
        hold_token: Option<&str>,
        verify_restart_target: impl FnOnce(&Path) -> io::Result<()>,
        start_daemon: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<RestoreOutcome> {
        let request = RestoreRequest {
            bin_dir: &self.bin,
            generation_id: GENERATION,
            names,
            all_members: false,
            hold_token,
            now: UNIX_EPOCH,
        };
        let members = preflight_with_probe(request, version).unwrap();
        let stage = stage_checked_restore(&self.bin, GENERATION, members, version).unwrap();
        let releases: BTreeMap<&'static str, ReleaseIdentity> = stage
            .members()
            .iter()
            .map(|member| {
                let identity = ReleaseIdentity {
                    version: member.version.clone(),
                    source_identity: format!("source-{}", member.name),
                    artifact_sha256: member.sha256.clone(),
                };
                (member.name, identity)
            })
            .collect();
        let source_commits: BTreeMap<&str, &str> = stage
            .members()
            .iter()
            .map(|member| {
                let commit = self.manifest["members"][member.name]["source_commit"]
                    .as_str()
                    .unwrap();
                (member.name, commit)
            })
            .collect();
        let seams = Seams {
            stage_set: &|request| {
                stage_with(request, |_| Ok(()), |_| Ok((2, Vec::new())), |_| Ok(()))
            },
            stage_companion: &|request| stage_component_with(request, |_| Ok(()), version),
            probe_version: &version,
        };
        execute_with(
            RestoreExecution {
                stage: &stage,
                generation_id: GENERATION,
                releases: &releases,
                source_commits: &source_commits,
                hold_token,
                now: moment(),
            },
            &seams,
            verify_restart_target,
            start_daemon,
        )
    }
}

#[test]
fn installs_the_generations_gdaemon_bytes() {
    let fixture = Fixture::new(&["gdaemon"]);
    fixture.restore(&["gdaemon"]).unwrap();
    assert_eq!(
        fixture.installed(&native_bin_name("gdaemon")),
        binary_bytes("gdaemon", RESTORED).as_bytes()
    );
}

#[test]
fn outcome_names_the_generation_the_restored_version_and_the_burn() {
    let fixture = Fixture::new(&["gdaemon"]);
    let outcome = fixture.restore(&["gdaemon"]).unwrap();
    assert_eq!(
        outcome,
        RestoreOutcome {
            generation: GENERATION.into(),
            restored: BTreeMap::from([("gdaemon", RESTORED.to_owned())]),
            burned: BTreeMap::from([("gdaemon", OUTGOING.to_owned())]),
            moved_aside: Vec::new(),
        }
    );
}

#[test]
fn records_the_version_and_source_identity_in_the_receipt() {
    let fixture = Fixture::new(&["gdaemon"]);
    fixture.restore(&["gdaemon"]).unwrap();
    let receipt: Value =
        serde_json::from_slice(&fixture.installed(".gdaemon-release-identity.json")).unwrap();
    assert_eq!(receipt["version"], RESTORED);
    assert_eq!(receipt["source_identity"], "source-gdaemon");
}

#[test]
fn records_the_manifest_source_commit_for_each_promoted_member() {
    let fixture = Fixture::new(&["gdaemon", "gterm"]);
    fixture.restore(&["gdaemon", "gterm"]).unwrap();
    let installed = &fixture.state()["installed"];
    assert_eq!(installed["gdaemon"]["source_commit"], "commit-gdaemon");
    assert_eq!(installed["gterm"]["source_commit"], "commit-gterm");
}

#[test]
fn copies_the_members_recorded_sidecars_from_the_generation() {
    let mut fixture = Fixture::new(&["gdaemon"]);
    fixture.record("gdaemon", ".gdaemon-install.json", b"{\"retained\":true}");
    fixture.install(".gdaemon-version", b"9.2.0\n");
    fixture.install(".gdaemon-install.json", b"{\"outgoing\":true}");
    fixture.restore(&["gdaemon"]).unwrap();
    assert_eq!(fixture.installed(".gdaemon-version"), b"9.1.2\n");
    assert_eq!(
        fixture.installed(".gdaemon-install.json"),
        b"{\"retained\":true}"
    );
}

#[test]
fn removes_installed_sidecars_the_generation_does_not_record_but_keeps_receipt_and_identity() {
    let fixture = Fixture::new(&["gdaemon"]);
    fixture.install(".gdaemon-install.json", b"{\"outgoing\":true}");
    fixture.install(".gdaemon-source-sha256", b"outgoing\n");
    let identity = fixture.installed(IDENTITY_STAMP_NAME);
    fixture.restore(&["gdaemon"]).unwrap();
    assert!(!fixture.bin.join(".gdaemon-install.json").exists());
    assert!(!fixture.bin.join(".gdaemon-source-sha256").exists());
    assert!(fixture.bin.join(".gdaemon-release-identity.json").is_file());
    assert_eq!(fixture.installed(IDENTITY_STAMP_NAME), identity);
}

#[test]
fn settles_a_companions_recorded_stamps_over_the_swap_stamps() {
    let mut fixture = Fixture::new(&["gterm"]);
    fixture.record("gterm", ".gterm-source-sha256", b"recorded\n");
    fixture.restore(&["gterm"]).unwrap();
    assert_eq!(
        fixture.installed(&native_bin_name("gterm")),
        binary_bytes("gterm", RESTORED).as_bytes()
    );
    assert_eq!(fixture.installed(".gterm-version"), b"9.1.2\n");
    assert_eq!(fixture.installed(".gterm-source-sha256"), b"recorded\n");
}

#[test]
fn removes_a_companion_stamp_the_generation_does_not_record() {
    let fixture = Fixture::new(&["gterm"]);
    fixture.restore(&["gterm"]).unwrap();
    assert_eq!(fixture.installed(".gterm-version"), b"9.1.2\n");
    assert!(!fixture.bin.join(".gterm-source-sha256").exists());
}

#[test]
fn leaves_the_installed_gobby_alias_untouched() {
    let mut fixture = Fixture::new(&["gclient"]);
    let alias = native_bin_name("gobby");
    fixture.record("gclient", &alias, b"retained alias");
    fixture.manifest["members"]["gclient"]["alias"] = json!(true);
    fixture.write_manifest();
    fixture.install(&alias, b"installed alias");
    fixture.restore(&["gclient"]).unwrap();
    assert_eq!(
        fixture.installed(&native_bin_name("gclient")),
        binary_bytes("gclient", RESTORED).as_bytes()
    );
    assert_eq!(fixture.installed(&alias), b"installed alias");
}

#[test]
fn moves_aside_an_installed_binary_that_reports_no_version() {
    let fixture = Fixture::new(&["gdaemon"]);
    fixture.install(&native_bin_name("gdaemon"), b"unversioned");
    let outcome = fixture.restore(&["gdaemon"]).unwrap();
    let aside = format!(
        ".{}.unverified-20261217T130000123456Z",
        native_bin_name("gdaemon")
    );
    assert_eq!(outcome.moved_aside, std::slice::from_ref(&aside));
    assert_eq!(fixture.installed(&aside), b"unversioned");
    assert!(outcome.burned.is_empty());
}

#[test]
fn burns_the_outgoing_version_and_never_the_restored_one() {
    let fixture = Fixture::new(&["gdaemon"]);
    fixture.restore(&["gdaemon"]).unwrap();
    let burned = &fixture.state()["burned"]["gdaemon"];
    assert_eq!(burned[OUTGOING]["generation"], GENERATION);
    assert_eq!(
        burned[OUTGOING]["burned_at"],
        "2026-12-17T13:00:00.123456+00:00"
    );
    assert!(burned.get(RESTORED).is_none());
}

#[test]
fn does_not_burn_a_member_whose_outgoing_version_equals_the_restored() {
    let fixture = Fixture::new(&["gdaemon"]);
    fixture.install(&native_bin_name("gdaemon"), b"gdaemon-rebuilt 9.1.2");
    let outcome = fixture.restore(&["gdaemon"]).unwrap();
    assert!(outcome.burned.is_empty());
    assert!(fixture.state().get("burned").is_none());
}

#[test]
fn checks_the_restart_target_after_promotion_and_burns_then_starts() {
    let fixture = Fixture::new(&["gdaemon"]);
    let events = RefCell::new(Vec::new());
    fixture
        .restore_with(
            &["gdaemon"],
            None,
            |bin_dir| {
                assert_eq!(
                    fs::read(bin_dir.join(native_bin_name("gdaemon"))).unwrap(),
                    binary_bytes("gdaemon", RESTORED).as_bytes()
                );
                assert!(fixture.state()["burned"]["gdaemon"][OUTGOING].is_object());
                events.borrow_mut().push("verify restart target");
                Ok(())
            },
            || {
                events.borrow_mut().push("start daemon");
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(
        events.into_inner(),
        ["verify restart target", "start daemon"]
    );
}

#[test]
fn without_gdaemon_skips_the_restart_check_and_still_starts() {
    let fixture = Fixture::new(&["gterm"]);
    let events = RefCell::new(Vec::new());
    fixture
        .restore_with(
            &["gterm"],
            None,
            |_| {
                events.borrow_mut().push("verify restart target");
                Ok(())
            },
            || {
                events.borrow_mut().push("start daemon");
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(events.into_inner(), ["start daemon"]);
}

#[test]
fn restores_with_the_hold_token_and_leaves_the_hold_stored() {
    let fixture = Fixture::new(&["gdaemon"]);
    let now = SystemTime::now();
    let token = set_hold(
        &fixture.bin,
        "#1",
        "session",
        now + Duration::from_secs(3600),
        now,
    )
    .unwrap();
    fixture
        .restore_with(&["gdaemon"], Some(&token), |_| Ok(()), || Ok(()))
        .unwrap();
    assert_eq!(
        fixture.installed(&native_bin_name("gdaemon")),
        binary_bytes("gdaemon", RESTORED).as_bytes()
    );
    assert!(
        hold_status(&fixture.bin, SystemTime::now())
            .unwrap()
            .is_some()
    );
}

#[test]
fn restores_set_members_together_and_burns_each() {
    let fixture = Fixture::new(&["gcode", "gdaemon"]);
    let outcome = fixture.restore(&["gcode", "gdaemon"]).unwrap();
    for name in ["gcode", "gdaemon"] {
        assert_eq!(
            fixture.installed(&native_bin_name(name)),
            binary_bytes(name, RESTORED).as_bytes()
        );
        assert_eq!(fixture.installed(&format!(".{name}-version")), b"9.1.2\n");
    }
    assert_eq!(
        outcome.burned,
        BTreeMap::from([
            ("gcode", OUTGOING.to_owned()),
            ("gdaemon", OUTGOING.to_owned())
        ])
    );
}

#[test]
fn restoring_gdaemon_leaves_gcode_and_ghook_untouched() {
    let fixture = Fixture::new(&["gcode", "gdaemon", "ghook"]);
    fixture.restore(&["gdaemon"]).unwrap();
    for name in ["gcode", "ghook"] {
        assert_eq!(
            fixture.installed(&native_bin_name(name)),
            binary_bytes(name, OUTGOING).as_bytes()
        );
    }
}
