use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(unix)]
use std::time::Duration;
use std::time::SystemTime;

use super::{AdmissionRequest, admit_with, same_legacy_executable_with};
#[cfg(unix)]
use super::{admit_binary_release, probe_native_version, probe_native_version_within};

const VERSION: &str = "9.8.7";
const HOLD_TOKEN: &str = "synthetic-release-hold";
const HOLD: &str = r#"{"hold":{"token":"synthetic-release-hold","task_id":"fixture-task","session_id":"fixture-session","expires_at":"2030-01-02T00:00:00Z","first_seq":42}}"#;

#[cfg(unix)]
fn executable(root: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = root.join(name);
    fs::write(
        &path,
        format!("#!/bin/sh\n[ \"$1\" = '--version' ] || exit 2\n{body}\n"),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

#[test]
fn the_production_version_probe_bound_is_five_seconds() {
    assert_eq!(
        super::VERSION_PROBE_TIMEOUT,
        std::time::Duration::from_secs(5)
    );
}

#[cfg(unix)]
#[test]
fn parses_the_first_numeric_version_and_strips_the_suffix() {
    let root = tempfile::tempdir().unwrap();
    let binary = executable(
        root.path(),
        "candidate",
        "printf 'fixture v9.8.7.6+build.2 then 1.2\n'",
    );
    assert_eq!(probe_native_version(&binary).as_deref(), Some("9.8.7.6"));
}

#[cfg(unix)]
#[test]
fn uses_stderr_when_stdout_is_whitespace() {
    let root = tempfile::tempdir().unwrap();
    let binary = executable(
        root.path(),
        "candidate",
        "printf ' \n'; printf 'fixture 9.8-beta\n' >&2",
    );
    assert_eq!(probe_native_version(&binary).as_deref(), Some("9.8"));
}

#[cfg(unix)]
#[test]
fn refuses_failed_or_truncated_probes_and_does_not_fall_back_from_nonempty_stdout() {
    let root = tempfile::tempdir().unwrap();
    for (name, body) in [
        ("failed", "printf '9.8.7\n'; exit 4"),
        ("truncated", "printf '9.8.7%70000s' ''"),
        ("preferred", "printf 'fixture only\n'; printf '9.8.7\n' >&2"),
    ] {
        let binary = executable(root.path(), name, body);
        assert_eq!(probe_native_version(&binary), None, "{name}");
    }
    assert_eq!(probe_native_version(&root.path().join("missing")), None);
}

#[cfg(unix)]
#[test]
fn times_out_a_process_even_after_it_writes_a_version() {
    let root = tempfile::tempdir().unwrap();
    let binary = executable(root.path(), "slow", "printf '9.8.7\n'; exec /bin/sleep 2");
    assert_eq!(
        probe_native_version_within(&binary, Duration::from_millis(50)),
        None
    );
}

struct LegacyFixture {
    root: tempfile::TempDir,
    scratch: PathBuf,
    candidate: PathBuf,
    installed: PathBuf,
}

impl LegacyFixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let scratch = root.path().join("scratch");
        fs::create_dir(&scratch).unwrap();
        let candidate = root.path().join("candidate");
        let installed = root.path().join("installed");
        fs::write(&candidate, b"artifact + candidate signature").unwrap();
        fs::write(&installed, b"artifact + installed signature").unwrap();
        Self {
            root,
            scratch,
            candidate,
            installed,
        }
    }

    fn copy_path(&self, command: &Command) -> PathBuf {
        let path = PathBuf::from(command.get_args().last().unwrap());
        assert!(path.starts_with(&self.scratch));
        assert!(path.is_file());
        path
    }

    fn assert_originals_and_cleanup(&self) {
        assert_eq!(
            fs::read(&self.candidate).unwrap(),
            b"artifact + candidate signature"
        );
        assert_eq!(
            fs::read(&self.installed).unwrap(),
            b"artifact + installed signature"
        );
        assert_eq!(fs::read_dir(&self.scratch).unwrap().count(), 0);
        assert_eq!(fs::read_dir(self.root.path()).unwrap().count(), 3);
    }
}

#[test]
fn normalizes_and_compares_only_private_scratch_copies() {
    let fixture = LegacyFixture::new();
    let mut options = Vec::new();
    let equal = same_legacy_executable_with(
        &fixture.scratch,
        &fixture.candidate,
        &fixture.installed,
        |command| {
            let path = fixture.copy_path(command);
            let mut args = command
                .get_args()
                .map(|arg| arg.to_str().unwrap().to_owned())
                .collect::<Vec<_>>();
            args.pop();
            if args == ["--remove-signature"] {
                fs::write(path, b"artifact").unwrap();
            }
            options.push(args);
            true
        },
    );
    assert!(equal);
    let sign = vec!["-f", "-s", "-", "-i", "gobby-release-comparison"];
    let strip = vec!["--remove-signature"];
    assert_eq!(options, [sign.clone(), strip.clone(), sign, strip]);
    fixture.assert_originals_and_cleanup();
}

#[test]
fn a_failed_comparison_command_removes_scratch_and_refuses() {
    let fixture = LegacyFixture::new();
    let mut calls = 0;
    let equal = same_legacy_executable_with(
        &fixture.scratch,
        &fixture.candidate,
        &fixture.installed,
        |command| {
            fixture.copy_path(command);
            calls += 1;
            false
        },
    );
    assert_eq!((equal, calls), (false, 1));
    fixture.assert_originals_and_cleanup();
}

fn request<'a>(bin_dir: &'a Path, candidate: &'a Path) -> AdmissionRequest<'a> {
    AdmissionRequest {
        name: "gcode",
        candidate,
        bin_dir,
        workspace: false,
        source_identity: None,
        hold_token: None,
        now: SystemTime::UNIX_EPOCH,
    }
}

fn state(bin_dir: &Path, payload: &str) {
    fs::create_dir(bin_dir.join("generations")).unwrap();
    fs::write(bin_dir.join("generations/state.json"), payload).unwrap();
}

#[test]
fn hold_refuses_before_candidate_hash_or_installed_probe() {
    let bin_dir = tempfile::tempdir().unwrap();
    state(bin_dir.path(), HOLD);
    let candidate = bin_dir.path().join("absent-candidate");
    let result = admit_with(
        request(bin_dir.path(), &candidate),
        |path| {
            assert_eq!(path, candidate);
            Some(VERSION.into())
        },
        |_, _| panic!("legacy comparison after hold refusal"),
    );
    assert_eq!(
        result.unwrap_err(),
        "gcode: promotion refused: the generation store is held by task fixture-task in session fixture-session until 2030-01-02T00:00:00Z; pass its hold token"
    );
}

#[test]
fn burn_refuses_before_candidate_hash_even_with_the_matching_hold_token() {
    let bin_dir = tempfile::tempdir().unwrap();
    let mut payload: serde_json::Value = serde_json::from_str(HOLD).unwrap();
    payload["burned"] = serde_json::json!({"gcode": { VERSION: {} }});
    state(bin_dir.path(), &payload.to_string());
    let candidate = bin_dir.path().join("absent-candidate");
    let mut input = request(bin_dir.path(), &candidate);
    input.hold_token = Some(HOLD_TOKEN);
    let result = admit_with(
        input,
        |path| {
            assert_eq!(path, candidate);
            Some(VERSION.into())
        },
        |_, _| panic!("legacy comparison after burn refusal"),
    );
    assert_eq!(
        result.unwrap_err(),
        "gcode: promotion refused: gcode 9.8.7 is burned; a burned version is never promoted again, so bump the patch version"
    );
}

#[cfg(unix)]
#[test]
fn admits_matching_legacy_bytes_with_the_hold_token_and_keeps_artifact_identity() {
    let root = tempfile::tempdir().unwrap();
    let bin_dir = root.path().join("bin");
    fs::create_dir(&bin_dir).unwrap();
    state(&bin_dir, HOLD);
    let candidate = executable(root.path(), "candidate", "printf 'fixture 9.8.7\n'");
    fs::copy(&candidate, bin_dir.join("gcode")).unwrap();
    let mut input = request(&bin_dir, &candidate);
    input.workspace = true;
    input.source_identity = Some("tree:synthetic-source");
    input.hold_token = Some(HOLD_TOKEN);
    let identity = admit_binary_release(input).unwrap();
    assert_eq!(identity.version, VERSION);
    assert_eq!(
        identity.source_identity,
        format!("artifact:{}", identity.artifact_sha256)
    );
    assert!(!bin_dir.join(".gcode-release-identity.json").exists());
}
