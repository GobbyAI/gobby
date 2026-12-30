//! `run_restore` in `src/gobby/install/bin_restore.py` and its tests in
//! `tests/install/test_bin_restore.py`: everything before the stop, and the order around it.

use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::super::execute::{Seams, execute_with};
use super::super::preflight_with_probe;
use super::super::stage::stage_checked_restore;
use super::*;
use crate::installed_set::promotion::generations::set_hold;
use crate::installed_set::promotion::release::file_digest;
use crate::installed_set::promotion::stage::{stage_component_with, stage_with};
use crate::installed_set::{IDENTITY_STAMP_NAME, native_bin_name};

const GENERATION: &str = "000001-20261217T130000Z";
const RESTORED: &str = "9.1.2";
const OUTGOING: &str = "9.2.0";
const DID_NOT_STOP: &str = "the daemon did not stop, so nothing was replaced";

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

/// The caller's side of a run: the start check and the stop, and what each saw.
struct Control<'c> {
    release_refusal: Option<&'c str>,
    start_refusal: Option<&'c str>,
    stops: bool,
    /// Runs inside the stop, after the start check has passed.
    on_stop: &'c dyn Fn(),
    /// What resolving bootstrap.yaml's `codesign_identity` returns.
    identity: Result<Option<CodesignIdentity>, IdentityRefusal>,
    /// For each identity resolution, the caller steps that had run before it.
    resolutions: RefCell<Vec<Vec<&'static str>>>,
    events: RefCell<Vec<&'static str>>,
    candidate: RefCell<Option<Candidate>>,
    /// The identity value the execution carried, once it ran.
    executed_identity: RefCell<Option<Option<String>>>,
}

/// The gdaemon candidate the start check saw, with its bytes, or `None` for no candidate.
type Candidate = Option<(PathBuf, Vec<u8>)>;

impl Default for Control<'_> {
    fn default() -> Self {
        Self {
            release_refusal: None,
            start_refusal: None,
            stops: true,
            on_stop: &|| {},
            identity: Ok(None),
            resolutions: RefCell::new(Vec::new()),
            events: RefCell::new(Vec::new()),
            candidate: RefCell::new(None),
            executed_identity: RefCell::new(None),
        }
    }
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
        fs::write(
            retained.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        Self {
            _root: root,
            bin,
            retained,
            manifest,
        }
    }

    fn installed(&self, name: &str) -> Vec<u8> {
        fs::read(self.bin.join(native_bin_name(name))).unwrap()
    }

    /// Every entry directly under the bin directory, by name.
    fn bin_entries(&self) -> Vec<String> {
        let mut entries: Vec<String> = fs::read_dir(&self.bin)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        entries
    }

    /// Run a restore of `names` with fake binaries, recording each caller step in `control`.
    fn run(
        &self,
        names: &[&str],
        hold_token: Option<&str>,
        control: &Control<'_>,
    ) -> io::Result<RestoreOutcome> {
        let request = RestoreRequest {
            bin_dir: &self.bin,
            generation_id: GENERATION,
            names,
            all_members: false,
            hold_token,
            now: moment(),
        };
        let seams = Seams {
            stage_set: &|request, _identity| {
                stage_with(request, |_| Ok(()), |_| Ok((2, Vec::new())), |_| Ok(()))
            },
            stage_companion: &|request, _identity| {
                stage_component_with(request, |_| Ok(()), version)
            },
            probe_version: &version,
        };
        let events = &control.events;
        run_with(
            Plan {
                generation_id: GENERATION,
                hold_token,
                now: moment(),
            },
            || {
                let members = preflight_with_probe(request, version)?;
                let mut stage = stage_checked_restore(&self.bin, GENERATION, members, version)?;
                stage.metadata.source_commits = stage
                    .members()
                    .iter()
                    .map(|member| {
                        let commit = self.manifest["members"][member.name]["source_commit"]
                            .as_str()
                            .unwrap();
                        (member.name, commit.to_owned())
                    })
                    .collect();
                Ok(stage)
            },
            |stage| match control.release_refusal {
                Some(refusal) => Err(refusal.to_owned()),
                None => Ok(stage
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
                    .collect()),
            },
            |candidate, _| {
                events.borrow_mut().push("start check");
                let seen = candidate.map(|path| (path.to_path_buf(), fs::read(path).unwrap()));
                *control.candidate.borrow_mut() = Some(seen);
                control.start_refusal.map(str::to_owned)
            },
            || {
                let so_far = events.borrow().clone();
                control.resolutions.borrow_mut().push(so_far);
                control.identity.clone()
            },
            || {
                events.borrow_mut().push("stop");
                (control.on_stop)();
                control.stops
            },
            |execution| {
                *control.executed_identity.borrow_mut() = Some(
                    execution
                        .identity
                        .map(|identity| identity.as_str().to_owned()),
                );
                execute_with(
                    execution,
                    &seams,
                    |_| {
                        events.borrow_mut().push("verify restart target");
                        Ok(())
                    },
                    || {
                        events.borrow_mut().push("start");
                        Ok(())
                    },
                )
            },
        )
    }
}

/// Whether a bin directory entry is named as a restore stage is: `.gobby-restore-` and 32
/// lowercase hex digits, matched on the whole name.
fn is_restore_stage(name: &str) -> bool {
    name.strip_prefix(".gobby-restore-").is_some_and(|suffix| {
        suffix.len() == 32
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

/// The restore stage directories left under the bin directory.
fn stages(fixture: &Fixture) -> Vec<String> {
    fixture
        .bin_entries()
        .into_iter()
        .filter(|name| is_restore_stage(name))
        .collect()
}

/// A probed restore stage is kept for the sweep (RED 4909, `restore/stage/tests.rs`): a
/// real 0700 directory directly under the bin directory, owned as the bin directory is,
/// holding only the staged copies of `members` at the restored version.
fn assert_kept_stage(fixture: &Fixture, name: &str, members: &[&str]) {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let path = fixture.bin.join(name);
    let metadata = fs::symlink_metadata(&path).unwrap();
    assert!(
        metadata.file_type().is_dir(),
        "{name} is not a real directory"
    );
    assert_eq!(metadata.permissions().mode() & 0o777, 0o700, "{name}");
    assert_eq!(
        metadata.uid(),
        fs::symlink_metadata(&fixture.bin).unwrap().uid()
    );
    let mut entries: Vec<String> = fs::read_dir(&path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    let mut expected: Vec<String> = members
        .iter()
        .flat_map(|member| [native_bin_name(member), format!(".{member}-version")])
        .collect();
    expected.sort();
    assert_eq!(
        entries, expected,
        "{name} holds more than the staged copies"
    );
    for member in members {
        assert_eq!(
            fs::read_to_string(path.join(native_bin_name(member))).unwrap(),
            binary_bytes(member, RESTORED)
        );
    }
}

/// The bin directory entries besides at most one kept restore stage, which is checked.
fn without_kept_stage(fixture: &Fixture, members: &[&str]) -> Vec<String> {
    let (kept, rest): (Vec<String>, Vec<String>) = fixture
        .bin_entries()
        .into_iter()
        .partition(|name| is_restore_stage(name));
    assert!(
        kept.len() <= 1,
        "more than one kept restore stage: {kept:?}"
    );
    for name in &kept {
        assert_kept_stage(fixture, name, members);
    }
    rest
}

#[test]
fn a_tampered_generation_is_refused_before_anything_stops() {
    let fixture = Fixture::new(&["gdaemon"]);
    fs::write(
        fixture.retained.join(native_bin_name("gdaemon")),
        "gdaemon tampered",
    )
    .unwrap();
    let before = fixture.bin_entries();
    let control = Control::default();
    let message = fixture
        .run(&["gdaemon"], None, &control)
        .unwrap_err()
        .to_string();
    assert_eq!(
        message,
        "refusing to restore: retained gdaemon differs from its manifest sha256"
    );
    assert!(control.events.borrow().is_empty());
    assert_eq!(fixture.bin_entries(), before);
    assert_eq!(
        fixture.installed("gdaemon"),
        binary_bytes("gdaemon", OUTGOING).as_bytes()
    );
}

#[test]
fn a_held_store_without_its_token_is_refused_before_the_stop() {
    let fixture = Fixture::new(&["gdaemon"]);
    set_hold(
        &fixture.bin,
        "#1",
        "session",
        moment() + Duration::from_secs(3600),
        moment(),
    )
    .unwrap();
    let control = Control::default();
    let message = fixture
        .run(&["gdaemon"], None, &control)
        .unwrap_err()
        .to_string();
    assert!(message.starts_with("refusing to restore: "), "{message}");
    assert!(message.contains("hold"), "{message}");
    assert!(control.events.borrow().is_empty());
    assert_eq!(
        fixture.installed("gdaemon"),
        binary_bytes("gdaemon", OUTGOING).as_bytes()
    );
}

#[test]
fn the_start_check_gets_a_staged_copy_of_the_restored_gdaemon() {
    let fixture = Fixture::new(&["gdaemon"]);
    let control = Control::default();
    fixture.run(&["gdaemon"], None, &control).unwrap();
    let seen = control.candidate.borrow_mut().take().unwrap();
    let (path, bytes) = seen.expect("the start check gets a gdaemon candidate");
    assert_eq!(bytes, binary_bytes("gdaemon", RESTORED).as_bytes());
    assert_eq!(path.parent().unwrap().parent().unwrap(), fixture.bin);
    assert!(!path.starts_with(&fixture.retained));
}

#[test]
fn without_gdaemon_the_start_check_gets_no_candidate() {
    let fixture = Fixture::new(&["gmcp"]);
    let control = Control::default();
    fixture.run(&["gmcp"], None, &control).unwrap();
    assert_eq!(*control.candidate.borrow(), Some(None));
}

#[test]
fn a_start_check_refusal_changes_nothing_and_never_stops() {
    let fixture = Fixture::new(&["gdaemon"]);
    let before = fixture.bin_entries();
    let control = Control {
        start_refusal: Some("the restored gdaemon cannot start"),
        ..Control::default()
    };
    let message = fixture
        .run(&["gdaemon"], None, &control)
        .unwrap_err()
        .to_string();
    assert_eq!(
        message,
        "refusing to restore: the restored gdaemon cannot start"
    );
    assert_eq!(*control.events.borrow(), ["start check"]);
    assert_eq!(without_kept_stage(&fixture, &["gdaemon"]), before);
    assert_eq!(
        fixture.installed("gdaemon"),
        binary_bytes("gdaemon", OUTGOING).as_bytes()
    );
}

#[test]
fn a_release_refusal_is_refused_before_the_start_check_and_the_stop() {
    let fixture = Fixture::new(&["gdaemon"]);
    let before = fixture.bin_entries();
    let control = Control {
        release_refusal: Some("gdaemon: source identity differs from the installed release"),
        ..Control::default()
    };
    let message = fixture
        .run(&["gdaemon"], None, &control)
        .unwrap_err()
        .to_string();
    assert_eq!(
        message,
        "refusing to restore: gdaemon: source identity differs from the installed release"
    );
    assert!(control.events.borrow().is_empty());
    assert_eq!(without_kept_stage(&fixture, &["gdaemon"]), before);
}

#[test]
fn a_daemon_that_does_not_stop_replaces_nothing_and_is_not_started() {
    let fixture = Fixture::new(&["gdaemon"]);
    let before = fixture.bin_entries();
    let control = Control {
        stops: false,
        ..Control::default()
    };
    let message = fixture
        .run(&["gdaemon"], None, &control)
        .unwrap_err()
        .to_string();
    assert_eq!(message, DID_NOT_STOP);
    assert_eq!(*control.events.borrow(), ["start check", "stop"]);
    assert_eq!(without_kept_stage(&fixture, &["gdaemon"]), before);
    assert_eq!(
        fixture.installed("gdaemon"),
        binary_bytes("gdaemon", OUTGOING).as_bytes()
    );
}

#[test]
fn an_invalid_signing_identity_is_refused_before_the_stop_and_changes_nothing() {
    let fixture = Fixture::new(&["gcode", "gdaemon", "ghook"]);
    let before = fixture.bin_entries();
    let generation_before = fs::read(fixture.retained.join("manifest.json")).unwrap();
    let control = Control {
        identity: Err(IdentityRefusal::LeadingDash),
        ..Control::default()
    };
    let message = fixture
        .run(&["gcode", "gdaemon", "ghook"], None, &control)
        .unwrap_err()
        .to_string();
    assert_eq!(
        message,
        "refusing to restore: bootstrap.yaml codesign_identity refused: leading_dash"
    );
    assert!(!control.events.borrow().contains(&"stop"));
    assert!(control.executed_identity.borrow().is_none());
    assert_eq!(fixture.bin_entries(), before);
    for name in ["gcode", "gdaemon", "ghook"] {
        assert_eq!(
            fixture.installed(name),
            binary_bytes(name, OUTGOING).as_bytes()
        );
    }
    assert_eq!(
        fs::read(fixture.retained.join("manifest.json")).unwrap(),
        generation_before
    );
}

#[test]
fn the_signing_identity_is_resolved_once_before_the_stop_and_carried_to_the_execution() {
    let fixture = Fixture::new(&["gdaemon"]);
    let control = Control {
        identity: Ok(Some(CodesignIdentity::for_tests("SENTINEL-RUN"))),
        ..Control::default()
    };
    fixture.run(&["gdaemon"], None, &control).unwrap();
    let resolutions = control.resolutions.borrow();
    assert_eq!(resolutions.len(), 1, "resolved exactly once");
    assert!(
        !resolutions[0].contains(&"stop"),
        "resolved before the stop"
    );
    assert_eq!(
        *control.executed_identity.borrow(),
        Some(Some("SENTINEL-RUN".to_owned()))
    );
}

#[test]
fn an_unset_signing_identity_carries_none_to_the_execution() {
    let fixture = Fixture::new(&["gdaemon"]);
    let control = Control::default();
    fixture.run(&["gdaemon"], None, &control).unwrap();
    assert_eq!(control.resolutions.borrow().len(), 1);
    assert_eq!(*control.executed_identity.borrow(), Some(None));
}

#[test]
fn orders_the_start_check_the_stop_the_replacement_the_restart_check_and_the_start() {
    let fixture = Fixture::new(&["gdaemon"]);
    let control = Control::default();
    let outcome = fixture.run(&["gdaemon"], None, &control).unwrap();
    assert_eq!(
        *control.events.borrow(),
        ["start check", "stop", "verify restart target", "start"]
    );
    assert_eq!(outcome.restored["gdaemon"], RESTORED);
    assert_eq!(
        fixture.installed("gdaemon"),
        binary_bytes("gdaemon", RESTORED).as_bytes()
    );
}

#[test]
fn restores_from_the_stage_after_the_retained_generation_is_gone() {
    let fixture = Fixture::new(&["gdaemon"]);
    // Pruning removes the restored generation once the daemon has stopped.
    let prune = || fs::remove_dir_all(&fixture.retained).unwrap();
    let control = Control {
        on_stop: &prune,
        ..Control::default()
    };
    let outcome = fixture.run(&["gdaemon"], None, &control).unwrap();
    assert_eq!(outcome.restored["gdaemon"], RESTORED);
    assert_eq!(
        fixture.installed("gdaemon"),
        binary_bytes("gdaemon", RESTORED).as_bytes()
    );
}

#[test]
fn a_restore_and_each_refusal_keep_at_most_their_own_probed_stage() {
    let fixture = Fixture::new(&["gdaemon"]);
    // Each run keeps at most one new stage, and the stages kept earlier stay as they were.
    let mut kept = Vec::<String>::new();
    let check = |kept: &mut Vec<String>| {
        let now = stages(&fixture);
        assert!(kept.iter().all(|name| now.contains(name)), "{now:?}");
        let new: Vec<&String> = now.iter().filter(|name| !kept.contains(name)).collect();
        assert!(new.len() <= 1, "more than one new restore stage: {new:?}");
        for name in &now {
            assert_kept_stage(&fixture, name, &["gdaemon"]);
        }
        *kept = now;
    };
    let refusing = Control {
        start_refusal: Some("no"),
        ..Control::default()
    };
    fixture.run(&["gdaemon"], None, &refusing).unwrap_err();
    check(&mut kept);
    let stopped = Control {
        stops: false,
        ..Control::default()
    };
    fixture.run(&["gdaemon"], None, &stopped).unwrap_err();
    check(&mut kept);
    fixture
        .run(&["gdaemon"], None, &Control::default())
        .unwrap();
    check(&mut kept);
}
