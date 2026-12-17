use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;
use std::time::Instant;

use gobby_core::version_pins::MANAGED_BIN_VERSION_PINS;

use super::*;

const PROVIDER: &str = "fixture-provider";

fn gcode_floor() -> &'static str {
    MANAGED_BIN_VERSION_PINS
        .iter()
        .find(|pin| pin.name == "gcode")
        .expect("gcode has a managed pin")
        .version
}

fn write_executable(path: &Path, body: &str) {
    std::fs::write(path, body).expect("write script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod script");
}

/// A stand-in `gcode`: `--version` runs `version_body`; any other call records its arguments, one
/// per line, in `pin.log` and runs `pin_body`.
fn fake_gcode(dir: &Path, version_body: &str, pin_body: &str) -> PathBuf {
    let gcode = dir.join("gcode");
    let log = dir.join("pin.log");
    write_executable(
        &gcode,
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then\n{version_body}\nfi\nprintf '%s\\n' \"$@\" > '{}'\n{pin_body}\n",
            log.display()
        ),
    );
    gcode
}

fn current_version() -> String {
    format!("echo 'gcode {}'; exit 0", gcode_floor())
}

fn pin_log(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join("pin.log")).ok()
}

fn index_pin(gcode: Option<PathBuf>, indexing_enabled: bool, timeout: Duration) -> IndexPin {
    IndexPin {
        indexing_enabled,
        gcode,
        env: ProviderEnvironment::from([("PATH".into(), "/usr/bin:/bin".into())]),
        timeout,
    }
}

async fn pin_failure(pin: &IndexPin, checkout: &Path) -> String {
    pin.pin(checkout)
        .await
        .expect_err("the pin should fail")
        .to_string()
}

#[tokio::test]
async fn pin_runs_gcode_pin_on_the_new_checkout() {
    let dir = tempfile::tempdir().expect("tempdir");
    let checkout = tempfile::tempdir().expect("checkout");
    let gcode = fake_gcode(dir.path(), &current_version(), "exit 0");
    let pin = index_pin(Some(gcode), true, IndexPin::DEFAULT_TIMEOUT);

    pin.pin(checkout.path()).await.expect("the pin succeeds");

    let expected = format!("pin\n--quiet\n--project\n{}\n", checkout.path().display());
    assert_eq!(pin_log(dir.path()).as_deref(), Some(expected.as_str()));
}

#[tokio::test]
async fn pin_is_skipped_when_code_indexing_is_off() {
    let dir = tempfile::tempdir().expect("tempdir");
    let checkout = tempfile::tempdir().expect("checkout");
    let gcode = fake_gcode(dir.path(), &current_version(), "exit 0");
    let pin = index_pin(Some(gcode), false, IndexPin::DEFAULT_TIMEOUT);

    pin.pin(checkout.path())
        .await
        .expect("a skipped pin is not a failure");

    assert_eq!(pin_log(dir.path()), None, "gcode must not run");
}

#[tokio::test]
async fn pin_fails_when_gcode_is_not_installed() {
    let checkout = tempfile::tempdir().expect("checkout");
    let pin = index_pin(None, true, IndexPin::DEFAULT_TIMEOUT);

    assert_eq!(
        pin_failure(&pin, checkout.path()).await,
        "gcode is not installed"
    );
}

#[tokio::test]
async fn pin_fails_when_the_gcode_binary_is_missing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let checkout = tempfile::tempdir().expect("checkout");
    let pin = index_pin(
        Some(dir.path().join("gcode")),
        true,
        IndexPin::DEFAULT_TIMEOUT,
    );

    let message = pin_failure(&pin, checkout.path()).await;
    assert!(
        message.starts_with("gcode binary not found"),
        "message: {message}"
    );
}

#[tokio::test]
async fn pin_fails_when_the_version_probe_fails() {
    let dir = tempfile::tempdir().expect("tempdir");
    let checkout = tempfile::tempdir().expect("checkout");
    let gcode = fake_gcode(dir.path(), "echo 'probe broke' >&2; exit 1", "exit 0");
    let pin = index_pin(Some(gcode), true, IndexPin::DEFAULT_TIMEOUT);

    assert_eq!(
        pin_failure(&pin, checkout.path()).await,
        "gcode version probe exited 1",
        "the message carries the exit code, never what the probe printed"
    );
    assert_eq!(pin_log(dir.path()), None, "no pin after a failed probe");
}

#[tokio::test]
async fn pin_fails_on_an_unparseable_version() {
    let dir = tempfile::tempdir().expect("tempdir");
    let checkout = tempfile::tempdir().expect("checkout");
    let gcode = fake_gcode(dir.path(), "echo 'gcode dev-build'; exit 0", "exit 0");
    let pin = index_pin(Some(gcode), true, IndexPin::DEFAULT_TIMEOUT);

    assert_eq!(
        pin_failure(&pin, checkout.path()).await,
        "unable to parse the gcode version"
    );
    assert_eq!(pin_log(dir.path()), None, "no pin after a failed probe");
}

#[tokio::test]
async fn pin_fails_on_a_gcode_older_than_the_pin() {
    let dir = tempfile::tempdir().expect("tempdir");
    let checkout = tempfile::tempdir().expect("checkout");
    let gcode = fake_gcode(dir.path(), "echo 'gcode 0.0.1'; exit 0", "exit 0");
    let pin = index_pin(Some(gcode), true, IndexPin::DEFAULT_TIMEOUT);

    assert_eq!(
        pin_failure(&pin, checkout.path()).await,
        format!("gcode >= {} required; found 0.0.1", gcode_floor())
    );
    assert_eq!(pin_log(dir.path()), None, "no pin after a failed probe");
}

#[tokio::test]
async fn pin_fails_when_gcode_pin_exits_non_zero() {
    let dir = tempfile::tempdir().expect("tempdir");
    let checkout = tempfile::tempdir().expect("checkout");
    let gcode = fake_gcode(
        dir.path(),
        &current_version(),
        "echo 'index busy' >&2; exit 7",
    );
    let pin = index_pin(Some(gcode), true, IndexPin::DEFAULT_TIMEOUT);

    assert_eq!(
        pin_failure(&pin, checkout.path()).await,
        "gcode pin exited 7",
        "the message carries the exit code, never what gcode printed"
    );
}

#[tokio::test]
async fn pin_fails_when_gcode_pin_times_out() {
    let dir = tempfile::tempdir().expect("tempdir");
    let checkout = tempfile::tempdir().expect("checkout");
    let gcode = fake_gcode(dir.path(), &current_version(), "exec sleep 30");
    let pin = index_pin(Some(gcode), true, Duration::from_millis(500));

    let started = Instant::now();
    let message = pin_failure(&pin, checkout.path()).await;
    assert!(message.starts_with("gcode timed out"), "message: {message}");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the pin must stop at its deadline"
    );
}

#[test]
fn gcode_resolution_prefers_the_managed_binary_then_path() {
    let managed = tempfile::tempdir().expect("managed");
    let on_path = tempfile::tempdir().expect("path");
    let path_env = format!("/nonexistent-gobby-dir:{}", on_path.path().display());
    write_executable(&on_path.path().join("gcode"), "#!/bin/sh\n");

    assert_eq!(resolve_gcode(Some(managed.path()), None), None);
    assert_eq!(
        resolve_gcode(Some(managed.path()), Some(&path_env)),
        Some(on_path.path().join("gcode"))
    );

    let not_executable = managed.path().join("gcode");
    std::fs::write(&not_executable, "#!/bin/sh\n").expect("write managed gcode");
    assert_eq!(
        resolve_gcode(Some(managed.path()), Some(&path_env)),
        Some(on_path.path().join("gcode")),
        "a managed gcode that cannot run is passed over"
    );

    write_executable(&not_executable, "#!/bin/sh\n");
    assert_eq!(
        resolve_gcode(Some(managed.path()), Some(&path_env)),
        Some(managed.path().join("gcode"))
    );
    assert_eq!(
        resolve_gcode(None, Some(&path_env)),
        Some(on_path.path().join("gcode"))
    );
}

#[derive(Clone, Copy)]
enum Answer {
    Installed,
    Unsupported,
    Failed,
    Panics,
}

struct RecordingInstaller {
    answer: Answer,
    requests: Mutex<Vec<ProviderHookRequest>>,
}

impl RecordingInstaller {
    fn new(answer: Answer) -> Arc<Self> {
        Arc::new(Self {
            answer,
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<ProviderHookRequest> {
        self.requests.lock().expect("requests").clone()
    }
}

impl ProviderHookInstaller for RecordingInstaller {
    fn install(
        &self,
        request: &ProviderHookRequest,
    ) -> Result<ProviderHookInstalled, ProviderHookError> {
        self.requests
            .lock()
            .expect("requests")
            .push(request.clone());
        match self.answer {
            Answer::Installed => Ok(ProviderHookInstalled {
                written: vec![request.project_path.join("settings.json")],
            }),
            Answer::Unsupported => Err(ProviderHookError::UnsupportedProvider(
                request.provider.clone(),
            )),
            Answer::Failed => Err(ProviderHookError::Failed("settings unreadable".into())),
            Answer::Panics => panic!("installer fault"),
        }
    }
}

fn expected_request(path: &Path) -> ProviderHookRequest {
    ProviderHookRequest {
        project_path: path.to_path_buf(),
        provider: PROVIDER.to_string(),
        mode: InstallMode::Project,
    }
}

async fn install_with(answer: Answer, provider: Option<&str>) -> (bool, Vec<ProviderHookRequest>) {
    let installer = RecordingInstaller::new(answer);
    let setup = ProviderHookSetup {
        provider: provider.map(str::to_string),
        installer: Arc::clone(&installer),
    };
    let installed = setup.install(Path::new("/fixture/checkout")).await;
    (installed, installer.requests())
}

#[tokio::test]
async fn provider_hooks_install_for_the_configured_provider() {
    let (installed, requests) = install_with(Answer::Installed, Some(PROVIDER)).await;

    assert!(installed);
    assert_eq!(requests, [expected_request(Path::new("/fixture/checkout"))]);
}

#[tokio::test]
async fn provider_hooks_are_skipped_without_a_provider() {
    let (installed, requests) = install_with(Answer::Installed, None).await;

    assert!(!installed);
    assert!(requests.is_empty(), "the installer must not run");
}

#[tokio::test]
async fn provider_hooks_report_an_unsupported_provider() {
    let (installed, requests) = install_with(Answer::Unsupported, Some(PROVIDER)).await;

    assert!(!installed);
    assert_eq!(requests, [expected_request(Path::new("/fixture/checkout"))]);
}

#[tokio::test]
async fn provider_hooks_report_an_installer_failure() {
    let (installed, requests) = install_with(Answer::Failed, Some(PROVIDER)).await;

    assert!(!installed);
    assert_eq!(requests, [expected_request(Path::new("/fixture/checkout"))]);
}

#[tokio::test]
async fn provider_hooks_survive_an_installer_panic() {
    let (installed, requests) = install_with(Answer::Panics, Some(PROVIDER)).await;

    assert!(!installed);
    assert_eq!(requests, [expected_request(Path::new("/fixture/checkout"))]);
}
