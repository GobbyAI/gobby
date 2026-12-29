use std::cell::RefCell;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Once;
use std::time::{Duration, Instant};

use gobby_core::acp::claude::{ClaudeCallbacks, ClaudeClient, ClaudeLaunchOptions};

use super::fixtures::{Fixture, python};

const SKIP_VERSION_CHECK: &str = "CLAUDE_AGENT_SDK_SKIP_VERSION_CHECK";
const PROBE_SCRIPT: &str = r#"
import json, os, pathlib, signal, sys, time

root = pathlib.Path(__file__).parent
order = root / "launch-order"
with order.open("a") as log:
    log.write("probe\n" if sys.argv[1:] == ["-v"] else "session\n")

if sys.argv[1:] == ["-v"]:
    response = (root / "probe-response").read_text()
    if response in {"slow", "term-resistant", "term-resistant-output"}:
        if response.startswith("term-resistant"):
            signal.signal(signal.SIGTERM, signal.SIG_IGN)
            (root / "probe-pid").write_text(str(os.getpid()))
        if response == "term-resistant-output":
            print("2.0.0 (Claude Code)", flush=True)
        time.sleep(4)
        (root / "slow-probe-finished").touch()
    elif response == "fail":
        sys.exit(17)
    elif response != "missing":
        print(response, flush=True)
    sys.exit(0)

request = json.loads(sys.stdin.readline())
assert request["request"]["subtype"] == "initialize"
probe_pid = root / "probe-pid"
if probe_pid.exists():
    try:
        os.kill(int(probe_pid.read_text()), 0)
    except ProcessLookupError:
        (root / "probe-reap-state").write_text("reaped")
    else:
        (root / "probe-reap-state").write_text("still present")
print(json.dumps({"type": "control_response", "response": {
    "subtype": "success", "request_id": request["request_id"], "response": {},
}}), flush=True)
sys.stdin.read()
"#;

struct VersionWarnings;

thread_local! {
    static WARNINGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

impl log::Log for VersionWarnings {
    fn enabled(&self, record: &log::Metadata<'_>) -> bool {
        record.level() == log::Level::Warn
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            let message = record.args().to_string();
            if message.contains("Minimum required version is") {
                WARNINGS.with_borrow_mut(|warnings| warnings.push(message));
            }
        }
    }

    fn flush(&self) {}
}

static INSTALL_LOGGER: Once = Once::new();

fn probe_fixture(response: &str) -> (Fixture, ClaudeLaunchOptions) {
    INSTALL_LOGGER.call_once(|| {
        log::set_logger(&VersionWarnings).expect("install fixture version-warning logger");
        log::set_max_level(log::LevelFilter::Warn);
    });
    let fixture = Fixture::new("claude_initialize_prompt");
    let cli_path = fixture.root.join("version-probe-claude");
    fs::write(
        &cli_path,
        format!("#!{}\n{PROBE_SCRIPT}", python().display()),
    )
    .unwrap();
    fs::set_permissions(&cli_path, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(fixture.root.join("probe-response"), response).unwrap();
    let options = ClaudeLaunchOptions {
        cli_path: Some(cli_path),
        cwd: fixture.cwd.clone(),
        parent_env: fixture.baseline.clone(),
        ..ClaudeLaunchOptions::default()
    };
    (fixture, options)
}

fn take_warnings() -> Vec<String> {
    WARNINGS.with_borrow_mut(std::mem::take)
}

async fn complete_session(options: ClaudeLaunchOptions) {
    let client = ClaudeClient::connect(options, ClaudeCallbacks::default())
        .await
        .expect("advisory version checking must permit normal initialization");
    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn claude_version_probe_warns_only_below_sdk_minimum() {
    for (version, expected_warning) in [("1.9.9", true), ("2.0.0", false), ("2.10.0", false)] {
        let (fixture, options) = probe_fixture(&format!("{version} (Claude Code)"));
        complete_session(options).await;
        assert_eq!(
            fs::read_to_string(fixture.root.join("launch-order")).unwrap(),
            "probe\nsession\n",
            "{version}"
        );
        let warnings = take_warnings();
        if expected_warning {
            assert_eq!(warnings.len(), 1, "{version}: {warnings:?}");
            assert!(warnings[0].contains("Minimum required version is 2.0.0"));
        } else {
            assert!(warnings.is_empty(), "{version}: {warnings:?}");
        }
    }
}

#[tokio::test]
async fn claude_version_probe_ignores_missing_output_and_failure() {
    for response in ["missing", "fail"] {
        let (fixture, options) = probe_fixture(response);
        complete_session(options).await;
        assert_eq!(
            fs::read_to_string(fixture.root.join("launch-order")).unwrap(),
            "probe\nsession\n",
            "{response}"
        );
        assert!(take_warnings().is_empty(), "{response}");
    }
}

#[tokio::test]
async fn claude_version_warning_omits_provider_output_and_path() {
    let version = "1.9.8";
    let path_segment = "version-probe-claude";
    let (_fixture, mut options) = probe_fixture(version);
    options.env_overrides.extend([
        ("SYNTHETIC_VERSION_TOKEN".into(), version.into()),
        ("SYNTHETIC_PATH_SECRET".into(), path_segment.into()),
    ]);
    complete_session(options).await;

    let warnings = take_warnings();
    assert_eq!(warnings.len(), 1);
    assert!(!warnings[0].contains(version));
    assert!(!warnings[0].contains(path_segment));
}

#[tokio::test]
async fn claude_version_probe_can_be_skipped_from_launch_environment() {
    for (parent, child_override, order) in [
        (Some("1"), None, "session\n"),
        (Some(""), None, "probe\nsession\n"),
        (None, Some("1"), "probe\nsession\n"),
        (Some("1"), Some(""), "session\n"),
    ] {
        let (fixture, mut options) = probe_fixture("2.0.0");
        if let Some(value) = parent {
            options
                .parent_env
                .insert(SKIP_VERSION_CHECK.into(), value.into());
        }
        if let Some(value) = child_override {
            options
                .env_overrides
                .insert(SKIP_VERSION_CHECK.into(), value.into());
        }
        complete_session(options).await;
        assert_eq!(
            fs::read_to_string(fixture.root.join("launch-order")).unwrap(),
            order,
            "skip setting in parent {parent:?}, child override {child_override:?}"
        );
        assert!(take_warnings().is_empty());
    }
}

#[tokio::test]
async fn claude_version_probe_times_out_before_initialization() {
    let (fixture, options) = probe_fixture("slow");
    let started = Instant::now();
    complete_session(options).await;
    assert_eq!(
        fs::read_to_string(fixture.root.join("launch-order")).unwrap(),
        "probe\nsession\n"
    );
    assert!(started.elapsed() >= Duration::from_secs(2));
    assert!(!fixture.root.join("slow-probe-finished").exists());
}

#[tokio::test]
async fn claude_version_probe_kills_and_reaps_a_term_resistant_child() {
    for response in ["term-resistant", "term-resistant-output"] {
        let (fixture, options) = probe_fixture(response);
        complete_session(options).await;
        assert_eq!(
            fs::read_to_string(fixture.root.join("launch-order")).unwrap(),
            "probe\nsession\n",
            "{response}"
        );
        assert!(
            !fixture.root.join("slow-probe-finished").exists(),
            "{response}: expected the probe to be killed before its natural exit"
        );
        assert_eq!(
            fs::read_to_string(fixture.root.join("probe-reap-state")).unwrap(),
            "reaped",
            "{response}"
        );
    }
}
