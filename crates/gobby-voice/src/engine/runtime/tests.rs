use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use gobby_voice_wire::{Event, PROTOCOL_VERSION, write_event};
use tempfile::TempDir;
use tokio::time::{advance, pause, resume, sleep, timeout};

use super::*;
use crate::engine::model_tests::{fixture_paths, write_fixture_models};

const BOUND: Duration = Duration::from_secs(8);

struct Fixture {
    _dir: TempDir,
    paths: LocalSpeechPaths,
    epoch: ConfigEpoch,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let epoch = ConfigEpoch {
            revision: 1,
            active_values: Arc::new(
                serde_json::from_value(serde_json::json!({
                    "voice.enabled": true,
                    "voice.tts_provider": "local",
                    "voice.tts_reference_audio": dir.path().join("reference.wav"),
                    "voice.tts_reference_text": "fixture reference transcript",
                }))
                .unwrap(),
            ),
        };
        Self {
            paths: fixture_paths(dir.path().join("fake-gvoice"), dir.path().to_owned()),
            _dir: dir,
            epoch,
        }
    }

    fn provision_weights(&self) {
        write_fixture_models(&self.paths.model_dir);
    }

    async fn install_ready_child(&self) {
        let mut encoded = Vec::new();
        write_event(
            &mut encoded,
            &Event::Ready {
                protocol: PROTOCOL_VERSION,
                sample_rate: 24_000,
            },
        )
        .await
        .unwrap();
        let mut script = String::from("#!/bin/sh\nprintf '");
        for byte in encoded {
            write!(script, "\\{byte:03o}").unwrap();
        }
        script.push_str("'\nexec /bin/cat >/dev/null\n");
        write_executable(&self.paths.executable, &script);
    }
}

fn write_executable(path: &Path, script: &str) {
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

async fn wait_for_status(
    runtime: &SpeechRuntime,
    settings: &SpeechSettings,
    want: impl Fn(Option<SpeechStatus>) -> bool,
) -> Result<(), tokio::time::error::Elapsed> {
    timeout(BOUND, async {
        while !want(runtime.status(settings)) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
}

async fn assert_retry(
    fixture: Fixture,
    initial: impl Fn(Option<SpeechStatus>) -> bool,
    repair: impl AsyncFnOnce(&Fixture),
) {
    let settings = SpeechSettings::from_epoch(&fixture.epoch);
    let runtime = Arc::new(SpeechRuntime::new(fixture.paths.clone()));
    let (_config, updates) = watch::channel(fixture.epoch.clone());
    let (stop, shutdown) = oneshot::channel();
    let task = tokio::spawn({
        let runtime = Arc::clone(&runtime);
        async move { runtime.run(updates, shutdown).await }
    });
    wait_for_status(&runtime, &settings, &initial)
        .await
        .expect("the initial attempt must settle");

    repair(&fixture).await;
    pause();
    advance(Duration::from_secs(50)).await;
    assert!(
        initial(runtime.status(&settings)),
        "do not retry before backoff"
    );
    advance(Duration::from_secs(12)).await;
    resume();
    let ready = wait_for_status(&runtime, &settings, |status| {
        matches!(status, Some(SpeechStatus::Ready))
    })
    .await;

    stop.send(()).unwrap();
    timeout(BOUND, task).await.unwrap().unwrap();
    assert!(
        ready.is_ok(),
        "warmup should retry without a new config epoch"
    );
}

#[tokio::test]
async fn warmup_retries_after_a_failed_first_start() {
    let fixture = Fixture::new();
    fixture.provision_weights();
    write_executable(&fixture.paths.executable, "#!/bin/sh\nexit 1\n");
    assert_retry(
        fixture,
        |status| matches!(status, Some(SpeechStatus::Failed(_))),
        async |fixture| fixture.install_ready_child().await,
    )
    .await;
}

#[tokio::test]
async fn warmup_retries_after_late_local_provisioning() {
    let fixture = Fixture::new();
    fixture.provision_weights();
    assert_retry(
        fixture,
        |status| matches!(status, Some(SpeechStatus::Refused(reason)) if reason == EngineError::LocalUnprovisioned.to_string()),
        async |fixture| fixture.install_ready_child().await,
    )
    .await;
}

#[tokio::test]
async fn warmup_doubles_the_second_failure_delay() {
    let fixture = Fixture::new();
    fixture.provision_weights();
    write_executable(&fixture.paths.executable, "#!/bin/sh\nexit 1\n");
    let settings = SpeechSettings::from_epoch(&fixture.epoch);
    let runtime = Arc::new(SpeechRuntime::new(fixture.paths.clone()));
    let (_config, updates) = watch::channel(fixture.epoch.clone());
    let (stop, shutdown) = oneshot::channel();
    let task = tokio::spawn({
        let runtime = Arc::clone(&runtime);
        async move { runtime.run(updates, shutdown).await }
    });
    wait_for_status(&runtime, &settings, |status| {
        matches!(status, Some(SpeechStatus::Failed(_)))
    })
    .await
    .expect("the initial attempt must fail");
    let first = runtime.engine(&fixture.epoch).unwrap();

    pause();
    advance(Duration::from_secs(62)).await;
    resume();
    wait_for_status(&runtime, &settings, |status| {
        matches!(status, Some(SpeechStatus::Failed(_)))
            && runtime
                .completed_warmups
                .load(std::sync::atomic::Ordering::Relaxed)
                == 2
    })
    .await
    .expect("the first retry must fail");
    let second = runtime.engine(&fixture.epoch).unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    fixture.install_ready_child().await;

    pause();
    let premature_retry = timeout(Duration::from_secs(100), async {
        while runtime
            .completed_warmups
            .load(std::sync::atomic::Ordering::Relaxed)
            == 2
        {
            sleep(Duration::from_secs(1)).await;
        }
    })
    .await;
    assert!(
        premature_retry.is_err(),
        "the second delay must exceed the first delay"
    );
    advance(Duration::from_secs(22)).await;
    resume();
    let ready = wait_for_status(&runtime, &settings, |status| {
        matches!(status, Some(SpeechStatus::Ready))
    })
    .await;

    stop.send(()).unwrap();
    timeout(BOUND, task).await.unwrap().unwrap();
    assert!(ready.is_ok(), "warmup should retry after the doubled delay");
}

#[tokio::test]
async fn warmup_shutdown_interrupts_a_retry_wait() {
    let fixture = Fixture::new();
    let settings = SpeechSettings::from_epoch(&fixture.epoch);
    let runtime = Arc::new(SpeechRuntime::new(fixture.paths.clone()));
    let (_config, updates) = watch::channel(fixture.epoch.clone());
    let (stop, shutdown) = oneshot::channel();
    let task = tokio::spawn({
        let runtime = Arc::clone(&runtime);
        async move { runtime.run(updates, shutdown).await }
    });
    wait_for_status(&runtime, &settings, |status| {
        matches!(status, Some(SpeechStatus::Refused(_)))
    })
    .await
    .expect("the missing local assets must be reported before shutdown");

    pause();
    stop.send(()).unwrap();
    timeout(Duration::from_secs(1), task)
        .await
        .expect("shutdown must interrupt the retry delay")
        .unwrap();
    assert!(runtime.status(&settings).is_none());
}

#[tokio::test]
async fn warmup_backoff_caps_and_retries_provisioned_assets_at_the_deadline() {
    let mut delays = RetryDelay::new();
    assert_eq!(
        [(); 6].map(|()| delays.after_failure().as_secs()),
        [60, 120, 240, 480, 600, 600]
    );
    delays.reset();
    assert_eq!(delays.after_failure().as_secs(), 60);

    let mut fixture = Fixture::new();
    super::super::model_tests::private_folder(&fixture.paths.model_dir);
    fixture.install_ready_child().await;
    let settings = SpeechSettings::from_epoch(&fixture.epoch);
    let runtime = Arc::new(SpeechRuntime::new(fixture.paths.clone()));
    let (config, updates) = watch::channel(fixture.epoch.clone());
    let (stop, shutdown) = oneshot::channel();
    let task = tokio::spawn({
        let runtime = Arc::clone(&runtime);
        async move { runtime.run(updates, shutdown).await }
    });
    wait_for_status(&runtime, &settings, |status| {
        matches!(status, Some(SpeechStatus::Downloadable))
    })
    .await
    .expect("the initial warmup must wait for missing local assets");

    fixture.provision_weights();
    pause();
    fixture.epoch.revision += 1;
    config.send(fixture.epoch.clone()).unwrap();
    advance(FIRST_RETRY - Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        runtime
            .completed_warmups
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    advance(Duration::from_secs(1)).await;
    resume();
    let ready = wait_for_status(&runtime, &settings, |status| {
        matches!(status, Some(SpeechStatus::Ready))
    })
    .await;

    stop.send(()).unwrap();
    timeout(BOUND, task).await.unwrap().unwrap();
    assert!(
        ready.is_ok(),
        "provisioned assets should load after the shared retry deadline"
    );
}
