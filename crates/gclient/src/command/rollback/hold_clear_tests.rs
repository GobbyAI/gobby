use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use gobby_core::installed_set::promotion::generations::{hold_status, set_hold};
use serde_json::{json, Value};
use tempfile::TempDir;

use super::{run_with_hold_clear_admission, OperatorOutput};

const CLEAR_GOLDEN: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/v3/cli_v1a_rollback_hold_clear.json"
));
const MISSING_PATH_GOLDEN: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/v3/cli_v1a_rollback_hold_clear_missing_path.json"
));
const SESSION: &str = "fixture-operator";
const TASK: &str = "fixture-task";
const CLEARED_REASON: &str = "cleared by gobby rollback hold clear";

struct Fixture {
    root: TempDir,
    checkout: PathBuf,
    bin: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("isolated rollback home");
        let checkout = root.path().join("checkout");
        let bin = root.path().join("bin");
        fs::create_dir(&checkout).expect("fixture checkout directory");
        fs::create_dir(&bin).expect("fixture binary directory");
        let config = root.path().join(".gobby");
        fs::create_dir(&config).expect("fixture account config directory");
        fs::write(config.join("bootstrap.yaml"), b"").expect("fixture operator bootstrap");
        git(&checkout, &["init", "--quiet"]);
        Self {
            root,
            checkout,
            bin,
        }
    }

    fn freeze_path(&self) -> PathBuf {
        self.checkout.join(".git/gobby/landing-freeze.json")
    }

    fn write_freeze(&self, task_id: Option<&str>) -> String {
        let path = self.freeze_path();
        fs::create_dir_all(path.parent().expect("freeze parent")).expect("freeze directory");
        let document = json!({
            "on": true,
            "reason": "fixture maintenance",
            "set_by_session_id": "fixture-owner",
            "set_at": "2026-01-01T00:00:00+00:00",
            "task_id": task_id,
        })
        .to_string();
        fs::write(path, &document).expect("seed freeze");
        document
    }

    fn seed_hold(&self) {
        let now = SystemTime::now();
        set_hold(
            &self.bin,
            TASK,
            "fixture-owner",
            now + Duration::from_secs(3_600),
            now,
        )
        .expect("seed generation hold");
    }

    fn hold_exists(&self) -> bool {
        hold_status(&self.bin, SystemTime::now())
            .expect("read fixture generation hold")
            .is_some()
    }

    fn clear(&self, checkout: &Path) -> OperatorOutput {
        self.clear_with_admission(checkout, || {
            gobby_core::activation::refusal_for_test("hold clear", self.root.path())
        })
    }

    fn clear_with_admission(
        &self,
        checkout: &Path,
        admission: impl FnOnce() -> Option<&'static str>,
    ) -> OperatorOutput {
        run_with_hold_clear_admission(
            &[
                "hold".to_owned(),
                "clear".to_owned(),
                "--path".to_owned(),
                checkout.to_str().expect("UTF-8 fixture path").to_owned(),
            ],
            &self.bin,
            Some(SESSION),
            SystemTime::now(),
            admission,
        )
    }
}

fn completed(output: Output, context: &str) {
    assert!(
        output.status.success(),
        "{context}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn git(checkout: &Path, args: &[&str]) {
    completed(
        Command::new("git")
            .current_dir(checkout)
            .args(args)
            .output()
            .expect("fixture git command"),
        "fixture git command",
    );
}

fn golden_response(document: &str, missing_path: &Path) -> OperatorOutput {
    let golden: Value = serde_json::from_str(document).expect("CLI golden");
    let response = &golden["response"];
    OperatorOutput {
        exit: i32::try_from(response["exit"].as_i64().expect("exit code"))
            .expect("small exit code"),
        stdout: response["stdout"].as_str().expect("stdout").to_owned(),
        stderr: response["stderr"].as_str().expect("stderr").replace(
            "@root:cwd@/no-such-checkout",
            missing_path.to_str().expect("UTF-8 fixture path"),
        ),
    }
}

#[test]
fn goldens_replay() {
    let fixture = Fixture::new();
    fixture.seed_hold();
    let missing_path = fixture.root.path().join("no-such-checkout");
    let missing = fixture.clear(&missing_path);
    let preserved_hold = fixture.hold_exists();
    let cleared = fixture.clear(&fixture.checkout);
    assert_eq!(
        [missing, cleared],
        [
            golden_response(MISSING_PATH_GOLDEN, &missing_path),
            golden_response(CLEAR_GOLDEN, &missing_path),
        ]
    );
    assert!(preserved_hold, "invalid paths must leave the hold intact");
    assert!(!fixture.hold_exists(), "valid clear must remove the hold");
}

#[test]
fn only_a_bound_freeze_is_cleared() {
    let fixture = Fixture::new();
    let original = fixture.write_freeze(None);
    let unbound = fixture.clear(&fixture.checkout);
    assert_eq!(unbound.exit, 0, "{unbound:?}");
    assert!(unbound.stdout.contains("it is off or not bound to a task"));
    assert_eq!(
        fs::read_to_string(fixture.freeze_path()).expect("retained freeze"),
        original
    );

    fixture.write_freeze(Some(TASK));
    let cleared = fixture.clear(&fixture.checkout);
    assert_eq!(cleared.exit, 0, "{cleared:?}");
    assert!(cleared
        .stdout
        .contains(&format!("Cleared the landing freeze bound to task {TASK}.")));
    assert_cleared_freeze(&fixture);
}

#[test]
fn spawned_admission_preserves_both_records() {
    let fixture = Fixture::new();
    fixture.seed_hold();
    fixture.write_freeze(Some(TASK));
    let hold = fixture.bin.join("generations").join("state.json");
    let freeze = fixture.freeze_path();
    let hold_before = fs::read(&hold).expect("stored hold record");
    let freeze_before = fs::read(&freeze).expect("stored freeze record");

    let refused = fixture.clear_with_admission(&fixture.checkout, || {
        gobby_core::activation::refusal("hold clear", true)
    });

    assert_eq!(refused.exit, 1, "{refused:?}");
    assert!(refused.stdout.is_empty(), "{refused:?}");
    assert!(refused.stderr.starts_with("Error: spawned_agent_refused:"));
    assert_eq!(fs::read(&hold).expect("retained hold record"), hold_before);
    assert_eq!(
        fs::read(&freeze).expect("retained freeze record"),
        freeze_before
    );
}

#[test]
fn python_written_records_are_read() {
    let fixture = Fixture::new();
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    completed(
        Command::new("uv")
            .current_dir(workspace)
            .env("GOBBY_HOME", fixture.root.path())
            .args(["run", "--no-sync", "--offline", "python", "-I", "-c"])
            .arg(
                "from datetime import UTC, datetime, timedelta\n\
                 from pathlib import Path\n\
                 from sys import argv\n\
                 from gobby.install.bin_generations import set_hold\n\
                 from gobby.tasks.landing_policy import write_freeze\n\
                 now = datetime.now(UTC)\n\
                 set_hold(Path(argv[1]), task_id=argv[3], session_id='python-fixture', \
                 expires_at=now + timedelta(hours=1), now=now)\n\
                 write_freeze(Path(argv[2]), on=True, reason='Python fixture', \
                 session_id='python-fixture', task_id=argv[3])",
            )
            .arg(&fixture.bin)
            .arg(fixture.checkout.join(".git"))
            .arg(TASK)
            .output()
            .expect("write the Python parity fixture"),
        "write the Python parity fixture",
    );
    assert!(fixture.hold_exists(), "Rust must read Python's stored hold");
    let cleared = fixture.clear(&fixture.checkout);
    assert_eq!(cleared.exit, 0, "{cleared:?}");
    assert!(!fixture.hold_exists(), "Python's hold must clear");
    assert_cleared_freeze(&fixture);
}

fn assert_cleared_freeze(fixture: &Fixture) {
    let content = fs::read(fixture.freeze_path()).expect("cleared freeze record");
    let record: Value = serde_json::from_slice(&content).expect("freeze JSON");
    assert_eq!(record["on"], false);
    assert_eq!(record["reason"], CLEARED_REASON);
    assert_eq!(record["set_by_session_id"], SESSION);
    assert!(record["task_id"].is_null());
    assert!(record["set_at"].as_str().is_some());
}
