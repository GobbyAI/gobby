use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fmt::Write;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::Utc;
use gobby_core::acp::{
    CallbackError, ChildEnvironment, SandboxLaunch, SandboxPrepare, SandboxRequest,
};
use gobby_core::child::fake::Record;
use gobby_core::family::websocket::{WsFrame, WsSendRefused, WsSender};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::hosts::launch::{
    AgyExecutableIdentity, AgyHookProof, AgyLaunchBinding, LaunchHistory, ProviderLaunch,
    SandboxPolicy, SandboxSnapshot,
};
use crate::hosts::ports::StoredChat;
use crate::hosts::{ChatHosts, HostPorts, ProviderHost};
use crate::lifecycle::{
    LifecycleDecision, LifecycleError, LifecycleEvent, LifecycleFuture, LifecyclePass,
    LifecyclePort, LifecycleSession, PromptDelivery,
};
use crate::turn_hooks::ContextQueue;
use crate::ws_config::{ChatMode, LiveConfig};
use crate::ws_heartbeat::{ChatRuntime, LiveConversation};
use crate::ws_turn::{TurnEnd, TurnHost, TurnIdentity, TurnRequest};

use super::super::Host;

#[path = "relaunch.rs"]
mod relaunch;
#[path = "stream_failures.rs"]
mod stream_failures;

const REGISTRATION: &[u8] = br#"{"gobby":{"PreToolUse":[{"command":"fixture-ghook"}]}}"#;

struct Fixture {
    root: TempDir,
    executable: PathBuf,
    records: PathBuf,
    profile: PathBuf,
    cwd: PathBuf,
    environment: ChildEnvironment,
    host: Arc<Host>,
}

impl Fixture {
    fn new(script: &str) -> Result<Self> {
        let driver = std::env::var_os("GOBBY_TEST_FAKE_CHILD")
            .context("nextest did not provide the fake AGY executable")?;
        let root = tempfile::tempdir()?;
        let root_path = root.path().canonicalize()?;
        let records = root_path.join("driver");
        let home = root_path.join("home");
        let profile = home.join(".gemini/config");
        let cwd = root_path.join("workspace with spaces");
        fs::create_dir_all(&profile)?;
        fs::create_dir(&records)?;
        fs::create_dir(&cwd)?;
        fs::write(profile.join("hooks.json"), REGISTRATION)?;
        fs::write(records.join(".fake-child-script"), script)?;
        let executable = records.join("agy");
        fs::copy(driver, &executable)?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
        let environment = ChildEnvironment::from([
            ("HOME".into(), home.into_os_string()),
            ("GOBBY_HOOKS_DISABLED".into(), "1".into()),
        ]);
        let host = Arc::new(Host::for_test(
            executable.clone(),
            environment.clone(),
            None,
        ));
        Ok(Self {
            root,
            executable,
            records,
            profile,
            cwd,
            environment,
            host,
        })
    }

    fn launch(&self) -> ProviderLaunch {
        ProviderLaunch {
            cwd: self.cwd.clone(),
            workspace_generation: 1,
            model: None,
            reasoning_effort: None,
            permission_mode: ChatMode::Normal,
            sandbox: SandboxSnapshot {
                policy_hash: "fixture-policy".into(),
                policy: SandboxPolicy::Disabled,
            },
            daemon_port: 1,
            websocket_port: 2,
            provider_resume_id: None,
            session_ref: None,
            source_session_id: None,
            history: LaunchHistory::None,
            system_prompt_override: None,
            agy_hook_proof: None,
        }
    }

    fn proof(&self, target: &TurnIdentity) -> Result<AgyHookProof> {
        self.proof_for(target, &self.launch().sandbox)
    }

    fn proof_for(&self, target: &TurnIdentity, sandbox: &SandboxSnapshot) -> Result<AgyHookProof> {
        let metadata = fs::metadata(&self.executable)?;
        let mut environment = self.environment.clone();
        environment.remove(OsStr::new("GOBBY_HOOKS_DISABLED"));
        environment.insert("GOBBY_WEB_CHAT_CHILD".into(), "1".into());
        environment.insert("GOBBY_SESSION_ID".into(), target.session_id.clone().into());
        environment.insert("GOBBY_PROJECT_ID".into(), target.project_id.clone().into());
        let fields = environment
            .iter()
            .flat_map(|(key, value)| [key.as_encoded_bytes(), value.as_encoded_bytes()]);
        let registration = fs::read(self.profile.join("hooks.json"))?;

        Ok(AgyHookProof::for_test(AgyLaunchBinding {
            provider: "agy".into(),
            target: target.clone(),
            executable: self.executable.clone(),
            executable_identity: AgyExecutableIdentity {
                volume: metadata.dev(),
                file: metadata.ino(),
                size: metadata.len(),
                modified: metadata.modified()?,
            },
            cwd: self.cwd.clone(),
            hook_registration: digest(b"agy-hook-registration", [registration.as_slice()]),
            hook_environment: digest(b"agy-hook-environment", fields),
            sandbox_policy: match &sandbox.policy {
                SandboxPolicy::Disabled => digest(b"agy-sandbox-disabled", []),
                SandboxPolicy::Enabled(policy) => digest(
                    b"agy-sandbox-enabled",
                    [
                        sandbox.policy_hash.as_bytes(),
                        serde_json::to_vec(policy)?.as_slice(),
                    ],
                ),
            },
        }))
    }

    fn with_sandbox(&mut self, prepare: SandboxPrepare) {
        self.host = Arc::new(Host::for_test(
            self.executable.clone(),
            self.environment.clone(),
            Some(prepare),
        ));
    }

    async fn record(&self) -> Result<Record> {
        record(&self.records, 1).await
    }

    fn sandboxed_launch(&self) -> ProviderLaunch {
        let mut launch = self.launch();
        launch.sandbox = SandboxSnapshot {
            policy_hash: "pinned-srt-fixture".into(),
            policy: SandboxPolicy::Enabled(json!({"backend": "srt"})),
        };
        launch
    }

    fn hosts(&self, target: &TurnIdentity, launch: ProviderLaunch) -> Arc<dyn TurnHost> {
        self.registry(self.ports(target, [launch]))
    }

    fn ports(
        &self,
        target: &TurnIdentity,
        launches: impl IntoIterator<Item = ProviderLaunch>,
    ) -> Arc<FixturePorts> {
        Arc::new(FixturePorts {
            target: target.clone(),
            cwd: self.cwd.clone(),
            launches: Mutex::new(launches.into_iter().collect()),
            confirmed: Mutex::default(),
        })
    }

    fn registry(&self, ports: Arc<FixturePorts>) -> Arc<ChatHosts> {
        let provider: Arc<dyn ProviderHost> = self.host.clone();
        Arc::new(ChatHosts::with_providers(
            ports,
            HashMap::from([("agy", provider)]),
        ))
    }
}

async fn record(directory: &std::path::Path, index: usize) -> Result<Record> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(record) = Record::read(directory, index) {
                return record;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("the authorized AGY child did not record a process start")
}

struct FixturePorts {
    target: TurnIdentity,
    cwd: PathBuf,
    launches: Mutex<VecDeque<ProviderLaunch>>,
    confirmed: Mutex<Option<String>>,
}

impl HostPorts for FixturePorts {
    fn read<'a>(
        &'a self,
        conversation_id: &'a str,
        session_hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<StoredChat>, String>> {
        Box::pin(async move {
            if conversation_id != self.target.conversation_id
                || session_hint.is_some_and(|hint| hint != self.target.session_id)
            {
                return Ok(None);
            }
            Ok(Some(StoredChat {
                target: self.target.clone(),
                config: LiveConfig {
                    provider: Some("agy".into()),
                    mode: ChatMode::Normal,
                    ..LiveConfig::default()
                },
                model: None,
                project_root: Some(self.cwd.clone()),
                approved_tools: Vec::new(),
                ended: false,
                cleared_external_id: None,
            }))
        })
    }

    fn launch<'a>(
        &'a self,
        _provider: &'a str,
        request: &'a TurnRequest,
        _row: &'a StoredChat,
    ) -> BoxFut<'a, Result<ProviderLaunch, String>> {
        Box::pin(async move {
            let mut launch = self
                .launches
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| "fixture launches already consumed".to_owned())?;
            if let Some(model) = &request.model {
                launch.model = Some(model.clone());
            }
            if launch.provider_resume_id.is_none() {
                launch
                    .provider_resume_id
                    .clone_from(&self.confirmed.lock().unwrap());
            }
            Ok(launch)
        })
    }

    fn activate<'a>(
        &'a self,
        _: &'a TurnIdentity,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(async { Ok(true) })
    }

    fn clear<'a>(&'a self, _: &'a TurnIdentity) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(async { Ok(true) })
    }

    fn persist_approval<'a>(
        &'a self,
        _target: &'a TurnIdentity,
        _key: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Err("AGY cannot persist a web-chat tool approval".into()) })
    }

    fn global_rules(&self) -> Option<Value> {
        None
    }

    fn set_context_route<'a>(
        &'a self,
        _target: &'a TurnIdentity,
        _model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn plan_timed_out<'a>(&'a self, _target: &'a TurnIdentity) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Err("unexpected fixture plan timeout".into()) })
    }
}

#[derive(Default)]
struct Frames {
    values: Mutex<Vec<Value>>,
    carried: Option<ContextQueue>,
}

impl WsSender for Frames {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async move {
            if let WsFrame::Text(text) = frame {
                let frame: Value = serde_json::from_str(&text).unwrap();
                if frame["type"] == "chat_stream"
                    && let Some(queue) = &self.carried
                {
                    assert!(
                        queue.lock().unwrap().is_empty(),
                        "output preceded prompt delivery"
                    );
                }
                self.values.lock().unwrap().push(frame);
            }
            Ok(())
        })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Default)]
struct LifecycleCalls(Mutex<Vec<LifecycleEvent>>);

impl LifecyclePort for LifecycleCalls {
    fn evaluate<'a>(
        &'a self,
        _session: &'a LifecycleSession,
        event: LifecycleEvent,
        _data: Map<String, Value>,
        _deadline: Instant,
    ) -> LifecycleFuture<'a, LifecyclePass> {
        Box::pin(async move {
            self.0.lock().unwrap().push(event);
            LifecyclePass {
                decision: LifecycleDecision::NoDecision,
                prompt_delivery: None,
                plan_write: None,
            }
        })
    }

    fn acknowledge_prompt<'a>(
        &'a self,
        _delivery: &'a mut PromptDelivery,
        _deadline: Instant,
    ) -> LifecycleFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async { Err(LifecycleError::Unavailable) })
    }
}

async fn run_turn(
    runtime: &ChatRuntime,
    hosts: &Arc<dyn TurnHost>,
    request: TurnRequest,
    output: Arc<Frames>,
) -> Result<()> {
    let turn = runtime
        .launch_turn(
            hosts,
            request.target.conversation_id.clone(),
            request,
            output,
            None,
        )
        .await
        .map_err(anyhow::Error::msg)
        .context("the fixture must reach the AGY provider")?;
    tokio::time::timeout(Duration::from_secs(5), turn)
        .await
        .context("the provider did not return a terminal result")??
        .map_err(|_| anyhow::anyhow!("the fixture output sender refused a frame"))?;
    Ok(())
}

fn queue_context(runtime: &ChatRuntime, target: &TurnIdentity) -> ContextQueue {
    runtime.register_conversation(
        target.conversation_id.clone(),
        LiveConversation {
            project_id: target.project_id.clone(),
            session_id: target.session_id.clone(),
            last_activity: Utc::now(),
        },
    );
    let queue = Arc::new(Mutex::new(vec![Arc::<str>::from("carried context")]));
    runtime.state().tool_contexts.insert(
        target.conversation_id.clone(),
        (target.clone(), queue.clone()),
    );
    queue
}

fn digest<'a>(tag: &'a [u8], fields: impl IntoIterator<Item = &'a [u8]>) -> [u8; 32] {
    let mut input = Vec::new();
    for field in std::iter::once(tag).chain(fields) {
        input.extend_from_slice(&(field.len() as u64).to_be_bytes());
        input.extend_from_slice(field);
    }
    Sha256::digest(input).into()
}

fn request() -> TurnRequest {
    TurnRequest {
        target: TurnIdentity {
            session_id: "22222222-0000-4000-8000-000000000001".into(),
            project_id: "33333333-0000-4000-8000-000000000001".into(),
            conversation_id: "gobby-fixture-conversation".into(),
        },
        request_id: "first".into(),
        message_id: None,
        provider: Some("agy".into()),
        model: None,
        content: "/fixture message".into(),
        content_blocks: Vec::new(),
        pending: None,
        live_config: None,
        injected_context: None,
    }
}

#[tokio::test]
async fn cancelled_agy_start_retains_its_watchdog_until_reap() -> Result<()> {
    use crate::hosts::tests::watchdog_fixture::{
        CHECK_PENDING, HeldWatchdog, WATCHDOG_LIMIT, process_exists,
    };
    let mut fixture = Fixture::new("")?;
    let host = Arc::get_mut(&mut fixture.host).expect("fixture owns AGY host");
    let config = Arc::get_mut(&mut host.config).context("fixture owns AGY launch config")?;
    let watchdog = HeldWatchdog::new(&config.watchdog_executable)?;
    config.watchdog_executable = watchdog.executable();
    let request = request();
    let launch = || -> Result<ProviderLaunch> {
        let mut launch = fixture.launch();
        launch.agy_hook_proof = Some(fixture.proof(&request.target)?);
        Ok(launch)
    };
    let pid = tokio::select! {
        pid = watchdog.entered() => pid?,
        _ = fixture.host.start(&request, launch()?) => {
            anyhow::bail!("AGY connect finished before the watchdog acknowledgement")
        }
    };
    assert!(
        !matches!(
            tokio::time::timeout(CHECK_PENDING, fixture.host.stop(&request.target)).await,
            Ok(Ok(_))
        ),
        "AGY Stop confirmed before its watchdog was reaped"
    );
    assert!(process_exists(pid));
    assert!(!matches!(
        tokio::time::timeout(CHECK_PENDING, fixture.host.start(&request, launch()?)).await,
        Ok(Ok(_))
    ));

    watchdog.release()?;
    let stopped = tokio::time::timeout(WATCHDOG_LIMIT, fixture.host.stop(&request.target))
        .await?
        .map_err(anyhow::Error::msg)?;
    assert!(matches!(stopped, crate::hosts::StopOutcome::Stopped));
    assert!(!process_exists(pid));
    assert!(fixture.host.start(&request, launch()?).await.is_ok());
    assert!(fixture.host.stop(&request.target).await.is_ok());
    Ok(())
}

#[tokio::test]
async fn agy_default_registry_refuses_even_when_a_fake_is_first_on_path() -> Result<()> {
    const PROBE: &str = "GOBBY_TEST_AGY_DORMANT_PATH";
    const TEST: &str = concat!(
        module_path!(),
        "::agy_default_registry_refuses_even_when_a_fake_is_first_on_path"
    );
    let fixture = Fixture::new("launch *\nexit 0\n")?;
    if let Some(path) = std::env::var_os(PROBE) {
        let records = PathBuf::from(path);
        let request = request();
        let mut launch = fixture.launch();
        launch.agy_hook_proof = Some(fixture.proof(&request.target)?);
        let hosts = ChatHosts::new(fixture.ports(&request.target, [launch]));
        assert!(hosts.prepare(&request).await.is_err());
        assert!(Record::read(&records, 1).is_none());

        let control = tokio::process::Command::new("agy")
            .current_dir(&records)
            .status()
            .await?;
        assert!(control.success());
        assert!(Record::read(&records, 1).is_some());
        return Ok(());
    }

    // Set PATH in a separate test process so parallel tests retain their environment.
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(fixture.records.clone()).chain(std::env::split_paths(&path)),
    )?;
    let (_, test) = TEST.split_once("::").context("qualified AGY test name")?;
    let result = tokio::process::Command::new(std::env::current_exe()?)
        .args(["--exact", test])
        .env("PATH", path)
        .env(PROBE, &fixture.records)
        .output()
        .await?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stdout)
    );
    assert!(
        Record::read(&fixture.records, 1).is_some(),
        "the forced PATH control ran"
    );
    Ok(())
}

#[tokio::test]
async fn serving_stop_keeps_agy_retryable_if_watchdog_proof_misses_the_cutoff() -> Result<()> {
    use crate::hosts::tests::watchdog_fixture::{HeldWatchdog, WATCHDOG_LIMIT, process_exists};
    let mut fixture = Fixture::new("")?;
    let host = Arc::get_mut(&mut fixture.host).expect("fixture owns AGY host");
    let config = Arc::get_mut(&mut host.config).context("fixture owns AGY launch config")?;
    let watchdog = HeldWatchdog::new(&config.watchdog_executable)?;
    config.watchdog_executable = watchdog.executable();
    let request = request();
    let mut launch = fixture.launch();
    launch.agy_hook_proof = Some(fixture.proof(&request.target)?);
    let pid = tokio::select! {
        pid = watchdog.entered() => pid?,
        _ = fixture.host.start(&request, launch) => {
            anyhow::bail!("AGY startup finished before the watchdog acknowledgement")
        }
    };
    assert!(process_exists(pid), "fixture has an unconfirmed AGY child");
    let cutoff = tokio::time::Instant::now() + Duration::from_millis(500);
    let stopped = tokio::time::timeout_at(
        cutoff + Duration::from_secs(1),
        fixture.host.stop_serving(&request.target, cutoff),
    )
    .await;
    let child_pending = process_exists(pid);

    watchdog.release()?;
    let retry_deadline = tokio::time::Instant::now() + WATCHDOG_LIMIT;
    let retried = tokio::time::timeout_at(
        retry_deadline,
        fixture.host.stop_serving(&request.target, retry_deadline),
    )
    .await?
    .map_err(anyhow::Error::msg)?;
    assert!(matches!(retried, crate::hosts::StopOutcome::Stopped));
    assert!(
        !process_exists(pid),
        "fixture retry reaps the original child"
    );

    assert!(
        stopped
            .expect("serving stop returns when the AGY proof cutoff expires")
            .is_err(),
        "serving stop must refuse a missing AGY watchdog proof"
    );
    assert!(child_pending, "fixture withheld the watchdog proof");
    Ok(())
}

#[tokio::test]
async fn agy_failed_stop_keeps_the_same_child_for_retry() -> Result<()> {
    let fixture = Fixture::new("launch *\nsleep 60000\nexit 0\n")?;
    let request = request();
    let target = &request.target;
    let mut first = fixture.launch();
    first.agy_hook_proof = Some(fixture.proof(target)?);
    let mut replacement = fixture.launch();
    replacement.agy_hook_proof = Some(fixture.proof(target)?);
    let ports = fixture.ports(target, [first, replacement]);
    let hosts = fixture.registry(ports.clone());
    hosts.prepare(&request).await.map_err(anyhow::Error::msg)?;
    fixture.record().await?;
    let original = fixture.host.slot(target).context("AGY child slot")?;
    original.fail_next_stop().await;

    assert!(fixture.host.stop(target).await.is_err());
    let retained = fixture
        .host
        .slot(target)
        .context("failed stop removed the slot")?;
    assert!(Arc::ptr_eq(&retained, &original));
    assert!(
        retained.owns_child().await,
        "failed stop released the child before a retry"
    );
    retained.fail_next_stop().await;
    let mut next = request.clone();
    next.request_id = "before-stop-confirmed".into();
    assert!(hosts.prepare(&next).await.is_err());
    assert_eq!(ports.launches.lock().unwrap().len(), 1);
    assert!(retained.owns_child().await);
    assert!(Record::read(&fixture.records, 2).is_none());

    assert!(fixture.host.stop(target).await.is_ok());
    assert!(fixture.host.slot(target).is_none());
    assert!(Record::read(&fixture.records, 2).is_none());
    Ok(())
}

#[tokio::test]
async fn agy_requires_launch_settings_and_matching_hook_proof() -> Result<()> {
    let fixture = Fixture::new("launch *\nsleep 60000\nexit 0\n")?;
    let request = request();

    assert!(
        fixture
            .host
            .start(&request, fixture.launch())
            .await
            .is_err()
    );
    assert!(Record::read(&fixture.records, 1).is_none());

    let mut changed_registration = fixture.launch();
    changed_registration.agy_hook_proof = Some(fixture.proof(&request.target)?);
    fs::write(fixture.profile.join("hooks.json"), b"{}")?;
    assert!(
        fixture
            .host
            .start(&request, changed_registration)
            .await
            .is_err()
    );
    assert!(Record::read(&fixture.records, 1).is_none());
    fs::write(fixture.profile.join("hooks.json"), REGISTRATION)?;

    let mut replaced_executable = fixture.launch();
    replaced_executable.agy_hook_proof = Some(fixture.proof(&request.target)?);
    let replacement = fixture.records.join("replacement");
    fs::copy(&fixture.executable, &replacement)?;
    fs::rename(replacement, &fixture.executable)?;
    assert!(
        fixture
            .host
            .start(&request, replaced_executable)
            .await
            .is_err()
    );
    assert!(Record::read(&fixture.records, 1).is_none());

    let mut disabled = fixture.launch();
    disabled.agy_hook_proof = Some(fixture.proof(&request.target)?);
    let settings = fixture.profile.join("settings.json");
    fs::write(&settings, br#"{"disableSlashCommands":true}"#)?;
    assert!(fixture.host.start(&request, disabled).await.is_err());
    assert!(Record::read(&fixture.records, 1).is_none());
    fs::remove_file(settings)?;

    for value in [" ", "--unsafe-option"] {
        for (model, effort, conversation) in [
            (Some(value), None, None),
            (None, Some(value), None),
            (None, None, Some(value)),
        ] {
            let mut invalid = fixture.launch();
            invalid.agy_hook_proof = Some(fixture.proof(&request.target)?);
            invalid.model = model.map(str::to_owned);
            invalid.reasoning_effort = effort.map(str::to_owned);
            invalid.provider_resume_id = conversation.map(str::to_owned);
            assert!(fixture.host.start(&request, invalid).await.is_err());
            assert!(Record::read(&fixture.records, 1).is_none());
        }
    }

    let mut valid = fixture.launch();
    valid.agy_hook_proof = Some(fixture.proof(&request.target)?);
    valid.model = Some("fixture-model".into());
    valid.reasoning_effort = Some("high".into());
    valid.provider_resume_id = Some("provider-conversation".into());
    fixture
        .host
        .start(&request, valid)
        .await
        .map_err(anyhow::Error::msg)
        .context("matching proof and an enabled profile must start AGY")?;
    let record = fixture.record().await?;
    let expected_args: Vec<OsString> = [
        fixture.executable.as_os_str(),
        OsStr::new("--input-format"),
        OsStr::new("stream-json"),
        OsStr::new("--output-format"),
        OsStr::new("stream-json"),
        OsStr::new("--disable-slash-commands"),
        OsStr::new("--dangerously-skip-permissions"),
        OsStr::new("--add-dir"),
        fixture.cwd.as_os_str(),
        OsStr::new("--print-timeout"),
        OsStr::new("2562047h"),
        OsStr::new("--model"),
        OsStr::new("fixture-model"),
        OsStr::new("--effort"),
        OsStr::new("high"),
        OsStr::new("--conversation"),
        OsStr::new("provider-conversation"),
    ]
    .into_iter()
    .map(OsStr::to_os_string)
    .collect();
    assert_eq!(record.argv, expected_args);
    assert_eq!(record.cwd, fixture.cwd);
    let environment: ChildEnvironment = record.env.into_iter().collect();
    for (key, expected) in [
        ("GOBBY_WEB_CHAT_CHILD", "1"),
        ("GOBBY_SESSION_ID", request.target.session_id.as_str()),
        ("GOBBY_PROJECT_ID", request.target.project_id.as_str()),
    ] {
        assert!(
            environment.get(OsStr::new(key)).map(OsString::as_os_str) == Some(OsStr::new(expected)),
            "incorrect child marker {key}"
        );
    }
    assert!(!environment.contains_key(OsStr::new("GOBBY_HOOKS_DISABLED")));
    assert!(Record::read(&fixture.records, 2).is_none());
    fixture
        .host
        .stop(&request.target)
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(())
}

#[tokio::test]
async fn agy_sends_slash_prefixed_prompt_as_message_text() -> Result<()> {
    let fixture = Fixture::new(concat!(
        "launch *\n",
        "expect-stdin-json {\"event\":\"user\",\"message\":{\"content\":\"/fixture message\"}}\n",
        "stdout {\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"conversation_id\":\"provider-id\",\"num_turns\":1}}\n",
        "sleep 60000\nexit 0\n",
    ))?;
    let request = request();
    let target = request.target.clone();
    let mut launch = fixture.launch();
    launch.reasoning_effort = Some("auto".into());
    launch.source_session_id = Some("gobby-source-id".into());
    launch.agy_hook_proof = Some(fixture.proof(&target)?);
    let hosts = fixture.hosts(&target, launch);
    let output = Arc::new(Frames::default());
    let runtime = ChatRuntime::default().with_turn_host(hosts.clone());
    run_turn(&runtime, &hosts, request, output.clone()).await?;

    let record = fixture.record().await?;
    assert!(
        record
            .argv
            .iter()
            .any(|arg| arg == "--disable-slash-commands")
    );
    for absent in [
        "--model",
        "--effort",
        "--conversation",
        "--sandbox=false",
        "gobby-source-id",
    ] {
        assert!(
            record.argv.iter().all(|arg| arg != absent),
            "unexpected argument {absent}"
        );
    }
    assert!(output.values.lock().unwrap().iter().any(|frame| {
        frame["type"] == "chat_stream"
            && frame["done"] == true
            && frame["sdk_session_id"] == "provider-id"
    }));
    hosts
        .end(&target, TurnEnd::Stop)
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(())
}

#[tokio::test]
async fn agy_streams_one_turn_and_acknowledges_before_output() -> Result<()> {
    let fixture = Fixture::new(concat!(
        "launch *\n",
        "expect-stdin-json {\"event\":\"user\",\"message\":{\"content\":\"<gobby-context>\\ncarried context\\n</gobby-context>\\n\\nFirst question\"}}\n",
        "stdout {\"event\":\"step_update\",\"step_update\":{\"conversation_id\":\"provider-id\",\"step_index\":1,\"state\":\"ACTIVE\",\"step_type\":\"agent_response\",\"text_delta\":\"first delta\"}}\n",
        "stdout {\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"conversation_id\":\"provider-id\",\"num_turns\":1,\"response\":\"first delta\",\"usage\":{\"input_tokens\":10,\"output_tokens\":3,\"cache_read_tokens\":5}}}\n",
        "expect-stdin-json {\"event\":\"user\",\"message\":{\"content\":\"Second question\"}}\n",
        "stdout {\"event\":\"step_update\",\"step_update\":{\"conversation_id\":\"provider-id\",\"step_index\":2,\"state\":\"ACTIVE\",\"step_type\":\"agent_response\",\"text_delta\":\"second delta\"}}\n",
        "stdout {\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"conversation_id\":\"provider-id\",\"num_turns\":2,\"response\":\"second delta\",\"usage\":{\"cache_read_input_tokens\":7}}}\n",
        "sleep 60000\nexit 0\n",
    ))?;
    let mut first = request();
    first.content = "First question".into();
    let target = first.target.clone();
    let mut second = first.clone();
    second.request_id = "second".into();
    second.content = "Second question".into();
    let mut launch = fixture.launch();
    launch.agy_hook_proof = Some(fixture.proof(&target)?);
    let hosts = fixture.hosts(&target, launch);
    let runtime = ChatRuntime::default().with_turn_host(hosts.clone());
    let queue = queue_context(&runtime, &target);
    let output = Arc::new(Frames {
        values: Mutex::default(),
        carried: Some(queue),
    });

    run_turn(&runtime, &hosts, first, output.clone()).await?;
    run_turn(&runtime, &hosts, second, output.clone()).await?;

    {
        let values = output.values.lock().unwrap();
        let streamed = values
            .iter()
            .filter(|frame| frame["type"] == "chat_stream")
            .collect::<Vec<_>>();
        assert_eq!(streamed.len(), 4, "one delta and one completion per turn");
        assert_eq!(streamed[0]["content"], "first delta");
        assert_eq!(streamed[1]["sdk_session_id"], "provider-id");
        assert_eq!(streamed[1]["usage"]["input_tokens"], 10);
        assert_eq!(streamed[1]["usage"]["output_tokens"], 3);
        assert_eq!(streamed[1]["usage"]["cache_read_input_tokens"], 5);
        assert_eq!(streamed[1]["usage"]["total_input_tokens"], 15);
        assert_eq!(streamed[2]["content"], "second delta");
        assert_eq!(streamed[3]["sdk_session_id"], "provider-id");
        assert_eq!(streamed[3]["request_id"], "second");
        assert!(streamed[3]["usage"]["input_tokens"].is_null());
        assert_eq!(streamed[3]["usage"]["cache_read_input_tokens"], 7);
        assert_eq!(streamed[3]["usage"]["total_input_tokens"], 7);
    }
    fixture.record().await?;
    assert!(Record::read(&fixture.records, 2).is_none());
    hosts
        .end(&target, TurnEnd::Stop)
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(())
}

#[tokio::test]
async fn agy_prepends_persona_for_new_conversations_and_omits_it_on_resume() -> Result<()> {
    for resume in [None, Some("provider-id")] {
        let expected = match resume {
            None => "selected persona\n\n/fixture message",
            Some(_) => "/fixture message",
        };
        let input = serde_json::json!({"event": "user", "message": {"content": expected}});
        let script = format!(
            "launch *\nexpect-stdin-json {input}\nstdout {{\"event\":\"result\",\"result\":{{\"status\":\"SUCCESS\",\"conversation_id\":\"provider-id\"}}}}\nsleep 60000\nexit 0\n"
        );
        let fixture = Fixture::new(&script)?;
        let request = request();
        let target = request.target.clone();
        let mut launch = fixture.launch();
        launch.provider_resume_id = resume.map(str::to_owned);
        launch.system_prompt_override = Some("selected persona".into());
        launch.agy_hook_proof = Some(fixture.proof(&target)?);
        let hosts = fixture.hosts(&target, launch);
        let runtime = ChatRuntime::default().with_turn_host(hosts.clone());
        let output = Arc::new(Frames::default());

        run_turn(&runtime, &hosts, request, output.clone()).await?;

        assert!(output.values.lock().unwrap().iter().any(|frame| {
            frame["type"] == "chat_stream"
                && frame["done"] == true
                && frame["sdk_session_id"] == "provider-id"
        }));
        hosts
            .end(&target, TurnEnd::Stop)
            .await
            .map_err(anyhow::Error::msg)?;
    }
    Ok(())
}

#[tokio::test]
async fn agy_retries_persona_on_a_fresh_launch_before_conversation_confirmation() -> Result<()> {
    let fixture = Fixture::new(concat!(
        "launch 1\n",
        "expect-stdin-json {\"event\":\"user\",\"message\":{\"content\":\"selected persona\\n\\n/fixture message\"}}\n",
        "write first-prompt-seen yes\n",
        "exit 2\n",
        "launch 2\n",
        "expect-stdin-json {\"event\":\"user\",\"message\":{\"content\":\"selected persona\\n\\n/fixture message\"}}\n",
        "stdout {\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"conversation_id\":\"provider-id\"}}\n",
        "sleep 60000\nexit 0\n",
    ))?;
    let request = request();
    let target = request.target.clone();
    let mut launches = Vec::new();
    for _ in 1..=2 {
        let mut launch = fixture.launch();
        launch.system_prompt_override = Some("selected persona".into());
        launch.agy_hook_proof = Some(fixture.proof(&target)?);
        launches.push(launch);
    }
    let hosts: Arc<dyn TurnHost> = fixture.registry(fixture.ports(&target, launches));
    let runtime = ChatRuntime::default().with_turn_host(hosts.clone());
    for attempt in 1..=2 {
        let mut request = request.clone();
        request.request_id = format!("attempt-{attempt}");
        let output = Arc::new(Frames::default());

        run_turn(&runtime, &hosts, request, output.clone()).await?;

        let confirmed = output.values.lock().unwrap().iter().any(|frame| {
            frame["type"] == "chat_stream"
                && frame["done"] == true
                && frame["sdk_session_id"] == "provider-id"
        });
        assert_eq!(confirmed, attempt == 2);
        assert_eq!(fs::read(fixture.cwd.join("first-prompt-seen"))?, b"yes");
        let child = record(&fixture.records, attempt).await?;
        assert!(
            child
                .argv
                .iter()
                .all(|argument| argument != "--conversation")
        );
        assert!(Record::read(&fixture.records, attempt + 1).is_none());
    }
    hosts
        .end(&target, TurnEnd::Stop)
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(())
}

#[tokio::test]
async fn agy_mcp_display_uses_the_envelope_server_and_never_requests_chat_approval() -> Result<()> {
    let mut script = String::from(concat!(
        "launch *\n",
        "expect-stdin-json {\"event\":\"user\",\"message\":{\"content\":\"/fixture message\"}}\n",
    ));
    for (index, state, server) in [
        (1, "ACTIVE", Some("foreign")),
        (1, "DONE", Some("foreign")),
        (2, "ACTIVE", Some("gobby")),
        (2, "DONE", Some("gobby")),
        (3, "ACTIVE", None),
        (3, "DONE", Some("gobby")),
    ] {
        writeln!(
            script,
            "stdout {}",
            json!({
                "event": "step_update",
                "step_update": {
                    "conversation_id": "provider-id",
                    "step_type": "tool",
                    "step_index": index,
                    "state": state,
                    "tool_name": "call_mcp_tool",
                    "tool_info": {
                        "parameters": {"ServerName": server, "ToolName": "call_tool"},
                        "output": "fixture result",
                    },
                },
            })
        )?;
    }
    script.push_str(concat!(
        "stdout {\"event\":\"step_update\",\"step_update\":{\"conversation_id\":\"provider-id\",\"step_index\":4,\"state\":\"ACTIVE\",\"step_type\":\"agent_response\",\"text_delta\":\"after observations\"}}\n",
        "stdout {\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"conversation_id\":\"provider-id\",\"num_turns\":1}}\n",
        "sleep 60000\nexit 0\n",
    ));
    let fixture = Fixture::new(&script)?;
    let request = request();
    let target = request.target.clone();
    let mut launch = fixture.launch();
    launch.agy_hook_proof = Some(fixture.proof(&target)?);
    let hosts = fixture.hosts(&target, launch);
    let output = Arc::new(Frames::default());
    let lifecycle = Arc::new(LifecycleCalls::default());
    let runtime = ChatRuntime::default()
        .with_turn_host(hosts.clone())
        .with_lifecycle(lifecycle.clone());

    run_turn(&runtime, &hosts, request, output.clone()).await?;

    {
        let values = output.values.lock().unwrap();
        let tool_frames = values
            .iter()
            .filter(|frame| frame["type"] == "tool_status")
            .collect::<Vec<_>>();
        assert_eq!(tool_frames.len(), 4);
        assert_eq!(tool_frames[0]["tool_call_id"], "provider-id:1");
        assert_eq!(tool_frames[0]["tool_name"], "mcp__foreign__call_tool");
        assert_eq!(tool_frames[0]["server_name"], "foreign");
        assert_eq!(tool_frames[1]["tool_call_id"], "provider-id:1");
        assert_eq!(tool_frames[1]["status"], "completed");
        assert_eq!(tool_frames[2]["tool_call_id"], "provider-id:2");
        assert_eq!(tool_frames[2]["tool_name"], "mcp__gobby__call_tool");
        assert_eq!(tool_frames[2]["server_name"], "gobby");
        assert_eq!(tool_frames[3]["tool_call_id"], "provider-id:2");
        assert_eq!(tool_frames[3]["status"], "completed");
        assert!(
            values
                .iter()
                .any(|frame| frame["content"] == "after observations")
        );
        assert!(values.iter().any(|frame| {
            frame["type"] == "chat_stream"
                && frame["done"] == true
                && frame["tool_calls_count"] == 2
        }));
    }
    assert!(lifecycle.0.lock().unwrap().is_empty());
    hosts
        .end(&target, TurnEnd::Stop)
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(())
}

#[tokio::test]
async fn agy_enabled_sandbox_refuses_absent_failed_and_unwrapped_preparation() -> Result<()> {
    let mut fixture = Fixture::new("launch *\nsleep 60000\nexit 0\n")?;
    let request = request();
    let target = &request.target;
    let mut launch = fixture.sandboxed_launch();
    launch.agy_hook_proof = Some(fixture.proof_for(target, &launch.sandbox)?);
    assert!(fixture.host.start(&request, launch).await.is_err());
    assert!(Record::read(&fixture.records, 1).is_none());

    fixture.with_sandbox(Arc::new(|_| {
        Box::pin(async { Err(CallbackError("fixture sandbox unavailable".into())) })
    }));
    let mut launch = fixture.sandboxed_launch();
    launch.agy_hook_proof = Some(fixture.proof_for(target, &launch.sandbox)?);
    assert!(fixture.host.start(&request, launch).await.is_err());
    assert!(Record::read(&fixture.records, 1).is_none());

    let cleanups = Arc::new(AtomicUsize::new(0));
    let observed = cleanups.clone();
    fixture.with_sandbox(Arc::new(move |request| {
        let observed = observed.clone();
        Box::pin(async move {
            Ok(SandboxLaunch {
                argv: request.argv,
                environment_overlay: ChildEnvironment::new(),
                cleanup: Box::new(move || {
                    observed.fetch_add(1, Ordering::SeqCst);
                }),
            })
        })
    }));
    let mut launch = fixture.sandboxed_launch();
    launch.agy_hook_proof = Some(fixture.proof_for(target, &launch.sandbox)?);
    assert!(fixture.host.start(&request, launch).await.is_err());
    assert!(Record::read(&fixture.records, 1).is_none());
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn agy_srt_wraps_only_verified_launches_and_cleans_up_once() -> Result<()> {
    let mut fixture = Fixture::new("launch *\nsleep 60000\nexit 0\n")?;
    let wrapper_dir = fixture.root.path().canonicalize()?.join("wrapper");
    fs::create_dir(&wrapper_dir)?;
    fs::write(
        wrapper_dir.join(".fake-child-script"),
        "launch *\nsleep 60000\nexit 0\n",
    )?;
    let wrapper = wrapper_dir.join("srt");
    fs::copy(&fixture.executable, &wrapper)?;
    let wrapper_arg = wrapper.clone().into_os_string();
    let cleanups = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::<SandboxRequest>::new()));
    let observed_cleanups = cleanups.clone();
    let observed_requests = requests.clone();
    fixture.with_sandbox(Arc::new(move |request| {
        let mut argv = vec![wrapper_arg.clone()];
        argv.extend(request.argv.iter().cloned());
        observed_requests.lock().unwrap().push(request);
        let observed_cleanups = observed_cleanups.clone();
        Box::pin(async move {
            Ok(SandboxLaunch {
                argv,
                environment_overlay: ChildEnvironment::from([
                    ("GOBBY_HOOKS_DISABLED".into(), "1".into()),
                    ("GOBBY_AGENT_API_TOKEN".into(), "fixture-token".into()),
                    ("GOBBY_SESSION_ID".into(), "wrong-session".into()),
                    ("GOBBY_PROJECT_ID".into(), "wrong-project".into()),
                    ("GOBBY_WEB_CHAT_CHILD".into(), "0".into()),
                ]),
                cleanup: Box::new(move || {
                    observed_cleanups.fetch_add(1, Ordering::SeqCst);
                }),
            })
        })
    }));
    let request = request();
    let target = &request.target;
    let mut wrong_policy = fixture.sandboxed_launch();
    wrong_policy.agy_hook_proof = Some(fixture.proof(target)?);
    assert!(fixture.host.start(&request, wrong_policy).await.is_err());
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
    assert!(Record::read(&wrapper_dir, 1).is_none());

    for process in 1..=2 {
        let mut launch = fixture.sandboxed_launch();
        launch.agy_hook_proof = Some(fixture.proof_for(target, &launch.sandbox)?);
        fixture
            .host
            .start(&request, launch)
            .await
            .map_err(anyhow::Error::msg)
            .context("verified SRT launch must use the prepared wrapper")?;
        let record = record(&wrapper_dir, process).await?;
        assert!(Record::read(&fixture.records, 1).is_none());
        {
            let requests = requests.lock().unwrap();
            let prepared = &requests[process];
            assert_eq!(prepared.provider, "agy");
            assert_eq!(prepared.workspace, fixture.cwd);
            assert_eq!(
                prepared.options.run_id.as_deref(),
                Some(target.session_id.as_str())
            );
            assert_eq!(prepared.options.policy, json!({"backend": "srt"}));
            assert_eq!((prepared.daemon_port, prepared.websocket_port), (1, 2));
            assert_eq!(prepared.argv.last().unwrap(), "--sandbox=false");
            assert_eq!(record.argv[0], wrapper.as_os_str());
            assert_eq!(record.argv[1..], prepared.argv);
        }
        let child_env: ChildEnvironment = record.env.into_iter().collect();
        for (key, expected) in [
            ("GOBBY_WEB_CHAT_CHILD", "1"),
            ("GOBBY_SESSION_ID", target.session_id.as_str()),
            ("GOBBY_PROJECT_ID", target.project_id.as_str()),
        ] {
            assert!(
                child_env.get(OsStr::new(key)).map(OsString::as_os_str)
                    == Some(OsStr::new(expected)),
                "sandbox overlay replaced {key}"
            );
        }
        for denied in ["GOBBY_HOOKS_DISABLED", "GOBBY_AGENT_API_TOKEN"] {
            assert!(!child_env.contains_key(OsStr::new(denied)));
        }
        assert_eq!(cleanups.load(Ordering::SeqCst), process);
        if process == 1 {
            fixture
                .host
                .stop(target)
                .await
                .map_err(anyhow::Error::msg)?;
        } else {
            fixture
                .host
                .interrupt(target)
                .await
                .map_err(anyhow::Error::msg)?;
        }
        assert_eq!(cleanups.load(Ordering::SeqCst), process + 1);
    }
    assert_eq!(requests.lock().unwrap().len(), 3);
    assert!(Record::read(&wrapper_dir, 3).is_none());
    Ok(())
}
