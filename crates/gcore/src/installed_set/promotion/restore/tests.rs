use std::fs;

use serde_json::{Value, json};
use tempfile::TempDir;

use super::cut::tests::Repo;
use super::*;
use crate::installed_set::promotion::release::file_digest;
use crate::installed_set::{IDENTITY_STAMP_NAME, native_bin_name};

const GENERATION: &str = "000001-20261217T130000Z";
const VERSION: &str = "9.1.2";

struct Fixture {
    _root: TempDir,
    bin: PathBuf,
    retained: PathBuf,
    manifest: Value,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        let retained = bin.join("generations").join(GENERATION);
        fs::create_dir_all(&retained).unwrap();
        let schema = identity("retained");
        let mut manifest = json!({
            "format": 1,
            "id": GENERATION,
            "seq": 1,
            "created_at": "2026-12-17T13:00:00+00:00",
            "schema_identity": schema,
            "members": {},
        });
        for name in ["gcode", "gdaemon", "ghook", "gterm"] {
            let binary = native_bin_name(name);
            let path = retained.join(&binary);
            fs::write(&path, format!("retained {name}")).unwrap();
            let version_file = format!(".{name}-version");
            fs::write(retained.join(&version_file), format!("{VERSION}\n")).unwrap();
            manifest["members"][name] = json!({
                "sha256": file_digest(&path).unwrap(),
                "version": VERSION,
                "files": [binary, version_file],
            });
        }
        fs::write(bin.join(native_bin_name("gdaemon")), b"installed daemon").unwrap();
        let fixture = Self {
            _root: root,
            bin,
            retained,
            manifest,
        };
        fixture.write_manifest();
        fixture.write_installed_identity(&schema);
        fixture
    }

    fn write_manifest(&self) {
        fs::write(
            self.retained.join("manifest.json"),
            self.manifest.to_string(),
        )
        .unwrap();
    }

    fn write_installed_identity(&self, value: &Value) {
        fs::write(self.bin.join(IDENTITY_STAMP_NAME), value.to_string()).unwrap();
    }

    fn write_state(&self, value: &Value) {
        fs::write(self.bin.join("generations/state.json"), value.to_string()).unwrap();
    }

    fn request<'a>(&'a self, names: &'a [&'a str]) -> RestoreRequest<'a> {
        RestoreRequest {
            bin_dir: &self.bin,
            generation_id: GENERATION,
            names,
            all_members: false,
            hold_token: None,
            now: SystemTime::UNIX_EPOCH,
        }
    }
}

fn identity(tag: &str) -> Value {
    json!({
        "runner_protocol": 1,
        "baseline_version": 1,
        "latest_version": 2,
        "baseline_checksum": "baseline",
        "latest_checksum": tag,
        "assets_root_hash": tag,
    })
}

fn version(path: &Path) -> Option<String> {
    path.file_name().map(|_| VERSION.to_owned())
}

fn member_names(members: &[RetainedMember]) -> Vec<&'static str> {
    members.iter().map(|member| member.name).collect()
}

#[test]
fn selects_default_explicit_and_all_members_without_replacing_installed_binary() {
    let fixture = Fixture::new();
    let default = preflight_with_probe(fixture.request(&[]), version).unwrap();
    assert_eq!(member_names(&default), ["gdaemon"]);
    assert_eq!(default[0].version, VERSION);
    assert!(
        default[0]
            .files
            .contains(&fixture.retained.join(native_bin_name("gdaemon")))
    );
    let explicit = preflight_with_probe(fixture.request(&["gterm", "gcode"]), version).unwrap();
    assert_eq!(member_names(&explicit), ["gterm", "gcode"]);
    let all = preflight_with_probe(
        RestoreRequest {
            all_members: true,
            ..fixture.request(&[])
        },
        version,
    )
    .unwrap();
    assert_eq!(member_names(&all), ["gcode", "gdaemon", "ghook", "gterm"]);
    assert_eq!(
        fs::read(fixture.bin.join(native_bin_name("gdaemon"))).unwrap(),
        b"installed daemon"
    );
}

#[test]
fn refuses_conflicting_or_unavailable_member_selection() {
    let fixture = Fixture::new();
    let conflict = preflight_with_probe(
        RestoreRequest {
            all_members: true,
            ..fixture.request(&["gdaemon"])
        },
        version,
    )
    .unwrap_err();
    assert!(conflict.contains("all members"), "{conflict}");
    let absent = preflight_with_probe(fixture.request(&["gmcp"]), version).unwrap_err();
    assert!(absent.contains("gmcp"), "{absent}");
}

#[test]
fn refuses_missing_retained_sidecar_before_version_probe() {
    let fixture = Fixture::new();
    fs::remove_file(fixture.retained.join(".gdaemon-version")).unwrap();
    let error = preflight_with_probe(fixture.request(&[]), |_| {
        panic!("a missing retained file must stop preflight before the version probe")
    })
    .unwrap_err();
    assert!(error.contains(".gdaemon-version"), "{error}");
}

#[test]
fn refuses_escaping_recorded_file_and_generation_id_before_probe() {
    fn refused(_: &Path) -> Option<String> {
        panic!("an unconfined retained path must not be probed");
    }
    let mut fixture = Fixture::new();
    fs::write(
        fixture.retained.parent().unwrap().join("outside"),
        b"outside",
    )
    .unwrap();
    fixture.manifest["members"]["gdaemon"]["files"] = json!(["../outside"]);
    fixture.write_manifest();
    assert!(preflight_with_probe(fixture.request(&[]), refused).is_err());
    assert!(
        preflight_with_probe(
            RestoreRequest {
                generation_id: "../bin",
                ..fixture.request(&[])
            },
            refused,
        )
        .is_err()
    );
}

#[cfg(unix)]
#[test]
fn refuses_symlink_retained_executable_with_matching_bytes_before_probe() {
    let fixture = Fixture::new();
    let binary = fixture.retained.join(native_bin_name("gdaemon"));
    let outside = fixture.bin.join("outside");
    fs::rename(&binary, &outside).unwrap();
    std::os::unix::fs::symlink(&outside, &binary).unwrap();
    let error = preflight_with_probe(fixture.request(&[]), |_| {
        panic!("a symlink must not be probed")
    })
    .unwrap_err();
    assert!(
        error.contains("retained") && error.contains("gdaemon"),
        "{error}"
    );
}

#[test]
fn refuses_retained_digest_and_probed_version_mismatch() {
    let fixture = Fixture::new();
    let error = preflight_with_probe(fixture.request(&[]), |_| Some("9.1.3".into())).unwrap_err();
    assert!(error.contains("version"), "{error}");
    fs::write(
        fixture.retained.join(native_bin_name("gdaemon")),
        b"different",
    )
    .unwrap();
    let error = preflight_with_probe(fixture.request(&[]), |_| {
        panic!("mismatched bytes must not be probed")
    })
    .unwrap_err();
    assert!(error.contains("sha256"), "{error}");
}

#[test]
fn reuses_hold_token_and_burned_version_admission() {
    let fixture = Fixture::new();
    let hold = json!({"token": "fixture-token", "task_id": "fixture", "session_id": "fixture", "expires_at": "2099-01-01T00:00:00Z", "first_seq": 1});
    fixture.write_state(&json!({"format": 1, "hold": hold}));
    let error = preflight_with_probe(fixture.request(&[]), |_| {
        panic!("held generation must not start any version probe")
    })
    .unwrap_err();
    assert!(error.contains("hold token"), "{error}");
    let request = || RestoreRequest {
        hold_token: Some("fixture-token"),
        ..fixture.request(&[])
    };
    assert_eq!(
        member_names(&preflight_with_probe(request(), version).unwrap()),
        ["gdaemon"]
    );
    fixture.write_state(&json!({"format": 1, "hold": hold, "burned": {"gdaemon": {VERSION: {}}}}));
    let error = preflight_with_probe(request(), |_| {
        panic!("burned generation must not start any version probe")
    })
    .unwrap_err();
    assert!(error.contains("burned"), "{error}");
}

#[test]
fn validates_the_whole_selection_before_probing_the_first_member() {
    let fixture = Fixture::new();
    fs::remove_file(fixture.retained.join(".gdaemon-version")).unwrap();
    let error = preflight_with_probe(fixture.request(&["gterm", "gdaemon"]), |_| {
        panic!("invalid later member must prevent even an earlier version probe")
    })
    .unwrap_err();
    assert!(error.contains(".gdaemon-version"), "{error}");
}

#[cfg(unix)]
#[test]
fn refuses_writable_retained_executable_before_probe() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let binary = fixture.retained.join(native_bin_name("gdaemon"));
    fs::set_permissions(binary, fs::Permissions::from_mode(0o664)).unwrap();
    let error = preflight_with_probe(fixture.request(&[]), |_| {
        panic!("group-writable retained binary must not start a version probe")
    })
    .unwrap_err();
    assert!(error.contains("owner-controlled regular file"), "{error}");
}

#[test]
fn different_schema_requires_all_coherent_members_even_with_standalone_selection() {
    let fixture = Fixture::new();
    fixture.write_installed_identity(&identity("other"));
    for names in [&["gdaemon"][..], &["gdaemon", "gterm"][..]] {
        let error = preflight_with_probe(fixture.request(names), version).unwrap_err();
        assert!(error.contains("schema identity"), "{error}");
    }
    let complete =
        preflight_with_probe(fixture.request(&["gcode", "gdaemon", "ghook"]), version).unwrap();
    assert_eq!(member_names(&complete), ["gcode", "gdaemon", "ghook"]);
    let standalone = preflight_with_probe(fixture.request(&["gterm"]), version).unwrap();
    assert_eq!(member_names(&standalone), ["gterm"]);
}

#[test]
fn runner_cut_refusal_precedes_native_probe() {
    let repo = Repo::new();
    let mut fixture = Fixture::new();
    fixture.manifest["members"]["gdaemon"]["source_commit"] = json!(repo.before);
    fixture.write_manifest();
    let error = preflight_admitted_with_probe(fixture.request(&[]), repo.source(), |_| {
        panic!("an unproven generation must never reach the native probe")
    })
    .unwrap_err();
    assert!(error.contains("does not descend"), "{error}");
}

#[test]
fn retention_refusal_precedes_native_probe_and_keeps_state_intact() {
    let repo = Repo::new();
    let mut fixture = Fixture::new();
    fixture.manifest["members"]["gdaemon"]["source_commit"] = json!(repo.after);
    fixture.write_manifest();
    let state = json!({"format": 1, "next_seq": 0});
    fixture.write_state(&state);
    let error = preflight_admitted_with_probe(fixture.request(&[]), repo.source(), |_| {
        panic!("retention must succeed before the native probe")
    })
    .unwrap_err();
    assert!(
        error.contains("generation retention unavailable"),
        "{error}"
    );
    assert_eq!(
        fs::read_to_string(fixture.bin.join("generations/state.json")).unwrap(),
        state.to_string()
    );
}

#[test]
fn admitted_restore_returns_checked_members_without_leaving_retention_probe_files() {
    let repo = Repo::new();
    let mut fixture = Fixture::new();
    fixture.manifest["members"]["gdaemon"]["source_commit"] = json!(repo.cut);
    fixture.write_manifest();
    let members =
        preflight_admitted_with_probe(fixture.request(&[]), repo.source(), version).unwrap();
    assert_eq!(member_names(&members), ["gdaemon"]);
    assert_eq!(
        fs::read_dir(fixture.bin.join("generations"))
            .unwrap()
            .count(),
        1
    );
    assert_eq!(
        fs::read(fixture.bin.join(native_bin_name("gdaemon"))).unwrap(),
        b"installed daemon"
    );
}

#[cfg(unix)]
#[test]
fn admitted_restore_stages_the_checked_executable_before_probing_it() {
    let repo = Repo::new();
    let mut fixture = Fixture::new();
    fixture.manifest["members"]["gdaemon"]["source_commit"] = json!(repo.after);
    fixture.write_manifest();
    let mut probes = Vec::new();
    let stage = stage_admitted_with_probe(fixture.request(&[]), repo.source(), |path| {
        probes.push(path.to_owned());
        version(path)
    })
    .unwrap();
    let binary = native_bin_name("gdaemon");
    assert_eq!(probes, [stage.directory().join(&binary)]);
    assert_eq!(
        stage.members()[0].sha256,
        fixture.manifest["members"]["gdaemon"]["sha256"]
            .as_str()
            .unwrap()
    );
    assert_eq!(
        fs::read(fixture.bin.join(binary)).unwrap(),
        b"installed daemon"
    );
    assert_eq!(fs::read_dir(&fixture.retained).unwrap().count(), 9);
}

#[cfg(unix)]
#[test]
fn refused_restore_does_not_create_a_private_stage_or_probe() {
    let repo = Repo::new();
    let mut fixture = Fixture::new();
    fixture.manifest["members"]["gdaemon"]["source_commit"] = json!(repo.before);
    fixture.write_manifest();
    let error = stage_admitted_with_probe(fixture.request(&[]), repo.source(), |_| {
        panic!("unadmitted restore must not reach an executable probe")
    })
    .err()
    .unwrap();
    assert!(error.contains("does not descend"), "{error}");
    assert_eq!(fs::read_dir(&fixture.bin).unwrap().count(), 3);
}
