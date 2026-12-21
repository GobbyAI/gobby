use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::MutexGuard;

use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::handshake::{
    AGENT_RUN_HEADER, CALLER_PROJECT_HEADER, CapabilityClaims, MANAGED_EXECUTION_HEADER,
    SESSION_HEADER, url_host_port,
};
use super::*;
use crate::local_token::AUTHORIZATION_HEADER;

thread_local! {
    pub(super) static REACHABILITY_SCRIPT: std::cell::RefCell<std::collections::VecDeque<bool>> =
        const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}

#[cfg(feature = "ai")]
struct ReachabilityScript;

#[cfg(feature = "ai")]
impl ReachabilityScript {
    fn new(sequence: impl IntoIterator<Item = bool>) -> Self {
        REACHABILITY_SCRIPT.with(|script| {
            assert!(script.borrow().is_empty());
            script.borrow_mut().extend(sequence);
        });
        Self
    }
}

#[cfg(feature = "ai")]
impl Drop for ReachabilityScript {
    fn drop(&mut self) {
        REACHABILITY_SCRIPT.with(|script| script.borrow_mut().clear());
    }
}

#[test]
#[cfg(feature = "ai")]
fn managed_effective_config_retains_offline_verdict_when_daemon_recovers() {
    let harness = Harness::new();
    let now = unix_now();
    let mut grant = fixture_grant(PrincipalKind::AgentRun);
    grant.issued_at = now - 100;
    grant.expires_at = now + 3500;
    grant.schema_identity.latest_version -= 1;
    grant = grant.with_checksum();
    let path = harness.home.join("run.json");
    write_grant_file(&path, &grant).expect("stale managed grant");
    let _env = PoisonedEnv::apply(&path);
    // SAFETY: PoisonedEnv holds TEST_ENV_LOCK and restores all changed variables.
    unsafe {
        std::env::set_var("GOBBY_AGENT_RUN_ID", "exec-1");
        std::env::remove_var("GOBBY_MANAGED_EXECUTION_ID");
        std::env::remove_var(crate::local_token::AGENT_API_TOKEN_ENV);
        std::env::set_var("GOBBY_SESSION_ID", "cli");
        std::env::set_var("GOBBY_PROJECT_ID", PROJECT);
    }
    let _script = ReachabilityScript::new([false, true]);
    let result =
        crate::ai::effective_config::daemon_mode_layers_at("http://127.0.0.1:1", &harness.home);
    assert!(
        matches!(
            result,
            Err(
                crate::ai::effective_config::EffectiveConfigError::Transport {
                    kind: crate::ai::effective_config::EffectiveConfigTransportKind::Unreachable,
                }
            )
        ),
        "offline acquisition must stay unreachable: {result:?}"
    );
    REACHABILITY_SCRIPT.with(|script| {
        assert_eq!(script.borrow().iter().copied().collect::<Vec<_>>(), [true]);
    });
}

const TOKEN: &str = "operator-token";

#[test]
fn capability_envelope_preserves_signed_grant_payload() {
    let grant = fixture_grant(PrincipalKind::AgentRun).with_checksum();
    let mut envelope = serde_json::to_value(&grant).expect("grant");
    envelope["managed_api_token"] = json!("fixture-capability");
    let parsed = parse_grant_json(&serde_json::to_vec(&envelope).expect("envelope"))
        .expect("known envelope metadata");
    assert!(parsed == grant);
    assert!(
        !String::from_utf8(parsed.model_dump_canonical().expect("canonical"))
            .expect("utf8")
            .contains("fixture-capability")
    );
    envelope["unexpected_metadata"] = json!(true);
    assert!(parse_grant_json(&serde_json::to_vec(&envelope).expect("envelope")).is_err());
}

#[test]
fn managed_handshake_reads_renewed_file_capability() {
    let harness = Harness::new();
    let mut managed = fixture_grant(PrincipalKind::AgentRun);
    managed.expires_at = NOW - 1;
    managed = managed.with_checksum();
    let path = harness.home.join("run.json");
    write_grant_file(&path, &managed).expect("private grant");
    let renewed_token = envelope_token(NOW + 60, PROJECT);
    let expired_token = envelope_token(NOW - 10, PROJECT);
    let mut payload = serde_json::to_value(&managed).expect("grant");
    payload["managed_api_token"] = json!(renewed_token);
    let bytes = serde_json::to_vec(&payload).expect("envelope");
    fs::write(&path, &bytes).expect("daemon-published renewal");
    let mut renewed = managed.clone();
    renewed.expires_at = NOW + 3000;
    if let PostgresCapability::Direct {
        credential_generation,
        ..
    } = &mut renewed.capabilities.postgres
    {
        *credential_generation += 1;
    }
    renewed = renewed.with_checksum();
    let scripted = spawn_managed_challenge(&renewed_token, renewed.clone());
    let mut request = harness.request(Some(scripted.url.clone()));
    request.managed_bootstrap = Some(path.clone());
    request.managed_envelope = Some(expired_token.clone());
    request.expected_execution_id = managed.principal.execution_id.clone();
    request.session_id = managed.principal.session_id.clone();
    let acquired = acquire_with(&request).expect("renewed capability handshake");
    let requests = join(scripted);
    assert!(
        requests
            .iter()
            .any(|request| request.contains(&format!("Bearer {renewed_token}")))
    );
    assert!(
        requests
            .iter()
            .all(|request| !request.contains(&expired_token))
    );
    assert_eq!(
        acquired.bundle.credential_generation(),
        renewed.credential_generation()
    );
    assert!(fs::read(path).expect("unchanged daemon envelope") == bytes);
}
const MACHINE: &str = "machine-test";
const PROJECT: &str = "project-test";
const NOW: i64 = 1_700_000_100;
/// Discard port. `AcquireCtx::from_request` falls back to the default dial URL
/// when the harness home has no `bootstrap.yaml`, and that default is the port a
/// local user's own daemon listens on, so a bare `request(None)` would probe it
/// and take live-daemon branches. Every test that does not stand up its own
/// server dials here instead and stays isolated.
const UNREACHABLE_DAEMON_URL: &str = "http://127.0.0.1:9";

struct Harness {
    _home: tempfile::TempDir,
    _project: tempfile::TempDir,
    home: PathBuf,
    project_root: PathBuf,
}

impl Harness {
    fn new() -> Self {
        let home = tempfile::tempdir().expect("home");
        let project = tempfile::tempdir().expect("project");
        fs::write(home.path().join("machine_id"), MACHINE).expect("machine");
        fs::write(
            home.path().join("bootstrap.yaml"),
            format!("api_key: {TOKEN}\n"),
        )
        .expect("API key");
        // Interactive grants bound to the fixture session present that session's credential.
        *super::bearer::TEST_PROCESS_RECORD
            .lock()
            .expect("record seam") = Some(crate::session_credential::SessionCredential {
            token: "session-credential".into(),
            session_id: "cli".into(),
            project_id: PROJECT.into(),
            provider_session_id: String::new(),
        });
        let gobby = project.path().join(".gobby");
        fs::create_dir_all(&gobby).expect("project dir");
        fs::write(
            gobby.join("project.json"),
            format!(r#"{{"id":"{PROJECT}","name":"test"}}"#),
        )
        .expect("project json");
        Self {
            home: home.path().to_path_buf(),
            project_root: project.path().to_path_buf(),
            _home: home,
            _project: project,
        }
    }

    fn request<'a>(&'a self, daemon_url: Option<String>) -> AcquireRequest<'a> {
        AcquireRequest {
            project_root: &self.project_root,
            project_id: None,
            home: Some(&self.home),
            daemon_url: Some(daemon_url.unwrap_or_else(|| UNREACHABLE_DAEMON_URL.to_string())),
            now: Some(NOW),
            session_id: Some("cli".into()),
            deadline: Some(Duration::from_secs(2)),
            stale_lock_after: Some(Duration::from_millis(200)),
            managed_bootstrap: None,
            managed_envelope: None,
            expected_execution_id: None,
        }
    }
}

#[test]
fn acquire_with_ignores_process_environment() {
    let harness = Harness::new();
    let grant = fixture_grant(PrincipalKind::Interactive);
    write_binding_for(&harness, "http://127.0.0.1:1", &grant.deployment.token);
    write_cache(&harness, &grant, None);

    let poison_dir = tempfile::tempdir().expect("poison home");
    let poison_grant = fixture_grant(PrincipalKind::AgentRun);
    let poison_path = poison_dir.path().join("poison.json");
    write_grant_file(&poison_path, &poison_grant).expect("poison grant");

    let _env = PoisonedEnv::apply(&poison_path);

    let acquired = acquire_with(&harness.request(Some("http://127.0.0.1:1".into())))
        .expect("isolated acquire_with");
    assert_eq!(acquired.source, GrantSource::Cache);
    assert_eq!(acquired.bundle.principal.kind, PrincipalKind::Interactive);

    let process = AcquireRequest::from_process(&harness.project_root).unwrap();
    assert_eq!(
        process.managed_bootstrap.as_deref(),
        Some(poison_path.as_path())
    );
    assert_eq!(
        process.expected_execution_id.as_deref(),
        Some("not-this-test")
    );
    assert_eq!(process.daemon_url.as_deref(), Some("http://127.0.0.1:9"));
}

#[test]
fn from_process_treats_blank_agent_token_as_absent() {
    let harness = Harness::new();
    let _env = PoisonedEnv::apply(&harness.home.join("unused-bootstrap.json"));
    for (token, expected) in [
        (None, None),
        (Some(""), None),
        (Some(" \t\n"), None),
        (Some("token"), Some("token")),
        (Some(" token "), Some(" token ")),
    ] {
        // SAFETY: PoisonedEnv holds TEST_ENV_LOCK and restores the token on drop.
        unsafe {
            match token {
                Some(value) => std::env::set_var(crate::local_token::AGENT_API_TOKEN_ENV, value),
                None => std::env::remove_var(crate::local_token::AGENT_API_TOKEN_ENV),
            }
        }
        let request = AcquireRequest::from_process(&harness.project_root).unwrap();
        assert_eq!(
            request.managed_envelope.as_deref(),
            expected,
            "blank tokens must be absent and nonblank tokens preserved"
        );
    }
}

#[test]
fn acquire_with_explicit_project_id_needs_no_project_root() {
    let harness = Harness::new();
    let _env = PoisonedEnv::apply(&harness.home.join("unused-bootstrap.json"));
    let grant = fixture_grant(PrincipalKind::Interactive);
    write_binding_for(&harness, "http://127.0.0.1:1", &grant.deployment.token);
    write_cache(&harness, &grant, None);

    let rootless = tempfile::tempdir().expect("rootless dir");
    let mut request = harness.request(Some("http://127.0.0.1:1".into()));
    request.project_root = rootless.path();
    request.project_id = Some(PROJECT.into());

    let acquired = acquire_with(&request).expect("acquire by explicit project id");
    assert_eq!(acquired.source, GrantSource::Cache);
    assert_eq!(acquired.bundle.principal.project_id, PROJECT);

    let process = AcquireRequest::from_process_for_project_id(PROJECT).unwrap();
    assert_eq!(process.project_id.as_deref(), Some(PROJECT));
    assert!(process.project_root.as_os_str().is_empty());
    assert_eq!(process.daemon_url.as_deref(), Some("http://127.0.0.1:9"));
}

#[test]
fn bootstrap_daemon_url_configuration_error_from_process_and_request() {
    let harness = Harness::new();
    let _env = PoisonedEnv::apply(&harness.home.join("unused-bootstrap.json"));
    // SAFETY: PoisonedEnv holds TEST_ENV_LOCK and restores these values on drop.
    unsafe {
        std::env::set_var("GOBBY_HOME", &harness.home);
        for name in ["GOBBY_DAEMON_URL", "GOBBY_PORT", "GOBBY_DAEMON_PORT"] {
            std::env::remove_var(name);
        }
    }
    for value in ["123", "true", "[]", "{}"] {
        fs::write(
            harness.home.join("bootstrap.yaml"),
            format!("daemon_url: {value}\n"),
        )
        .unwrap();
        let mut request = harness.request(None);
        request.daemon_url = None;
        let errors = [
            AcquireRequest::from_process(&harness.project_root)
                .err()
                .unwrap(),
            acquisition::AcquireCtx::from_request(&request)
                .err()
                .unwrap(),
        ];
        for error in errors {
            assert_eq!(
                error,
                GrantError::BootstrapConfig("daemon_url must be a string".into())
            );
            assert_eq!(error.cli_code(), "bootstrap_config");
            assert_eq!(
                error.to_string(),
                "bootstrap configuration error: daemon_url must be a string"
            );
            assert_eq!(error.exit_status(), 2);
            assert!(!error.is_retryable_presentation());
        }
    }
}

#[test]
fn bracketed_ipv6_daemon_url_without_port_uses_default_port() {
    let default = crate::bootstrap::DEFAULT_DAEMON_PORT;
    for (url, host) in [
        ("http://[::1]", "::1"),
        ("http://[::1]/", "::1"),
        ("http://127.0.0.1", "127.0.0.1"),
    ] {
        assert_eq!(
            url_host_port(url),
            Ok((host.to_string(), default)),
            "url={url}"
        );
    }
    assert_eq!(
        url_host_port("http://[::1]:61000"),
        Ok(("::1".to_string(), 61000))
    );
    for url in ["http://[::1", "http://[::1]x", "http://[::1]:"] {
        let error = url_host_port(url).expect_err("malformed bracketed daemon url");
        assert_eq!(
            error,
            GrantError::BootstrapConfig("invalid daemon url".into()),
            "url={url}"
        );
        assert_eq!(error.exit_status(), 2);
        assert!(!error.is_retryable_presentation());
    }
}

#[test]
fn unbracketed_ipv6_daemon_url_is_configuration_error() {
    for url in [
        "http://::1",
        "http://::1/",
        "http://fe80::1",
        "http://::1:61000",
    ] {
        let error = url_host_port(url).expect_err("unbracketed ipv6 daemon url");
        assert_eq!(
            error,
            GrantError::BootstrapConfig("invalid daemon url".into()),
            "url={url}"
        );
        assert_eq!(error.exit_status(), 2);
        assert!(!error.is_retryable_presentation());
    }
    assert_eq!(
        url_host_port("http://127.0.0.1:61000"),
        Ok(("127.0.0.1".to_string(), 61000))
    );
}

#[test]
fn invalid_daemon_url_syntax_is_configuration_error() {
    let harness = Harness::new();
    let _env = PoisonedEnv::apply(&harness.home.join("unused-bootstrap.json"));
    // SAFETY: PoisonedEnv holds TEST_ENV_LOCK and restores these values on drop.
    unsafe {
        std::env::set_var("GOBBY_HOME", &harness.home);
        for name in [
            "GOBBY_MANAGED_EXECUTION_BOOTSTRAP",
            "GOBBY_AGENT_RUN_ID",
            "GOBBY_MANAGED_EXECUTION_ID",
            crate::local_token::AGENT_API_TOKEN_ENV,
            "GOBBY_PORT",
            "GOBBY_DAEMON_PORT",
        ] {
            std::env::remove_var(name);
        }
    }
    for url in [
        "http://127.0.0.1:not-a-port",
        "http://127.0.0.1:65536",
        "http://:60887",
        "http://[::1]:not-a-port",
        "http://[]:60887",
    ] {
        for from_override in [false, true] {
            fs::write(
                harness.home.join("bootstrap.yaml"),
                format!("daemon_url: '{url}'\n"),
            )
            .unwrap();
            // SAFETY: The environment lock and restoration remain held above.
            unsafe {
                if from_override {
                    std::env::set_var("GOBBY_DAEMON_URL", url);
                    fs::write(harness.home.join("bootstrap.yaml"), "{}\n").unwrap();
                } else {
                    std::env::remove_var("GOBBY_DAEMON_URL");
                }
            }
            let request = AcquireRequest::from_process(&harness.project_root).unwrap();
            let error = acquire_with(&request).expect_err("invalid daemon URL");
            assert_eq!(
                error,
                GrantError::BootstrapConfig("invalid daemon url".into()),
                "url={url}, override={from_override}"
            );
            assert_eq!(error.exit_status(), 2);
            assert!(!error.is_retryable_presentation());
        }
    }
}

struct PoisonedEnv {
    _lock: MutexGuard<'static, ()>,
    saved: [(&'static str, Option<OsString>); 10],
}

impl PoisonedEnv {
    fn apply(poison_path: &Path) -> Self {
        let lock = crate::config::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved = [
            "GOBBY_MANAGED_EXECUTION_BOOTSTRAP",
            "GOBBY_AGENT_RUN_ID",
            "GOBBY_MANAGED_EXECUTION_ID",
            crate::local_token::AGENT_API_TOKEN_ENV,
            "GOBBY_DAEMON_URL",
            "GOBBY_SESSION_ID",
            "GOBBY_PROJECT_ID",
            "GOBBY_HOME",
            "GOBBY_PORT",
            "GOBBY_DAEMON_PORT",
        ]
        .map(|name| (name, std::env::var_os(name)));
        // SAFETY: TEST_ENV_LOCK serializes env mutation; Drop restores every
        // saved value, including during unwinding, while the lock is held.
        unsafe {
            std::env::set_var("GOBBY_MANAGED_EXECUTION_BOOTSTRAP", poison_path);
            std::env::set_var("GOBBY_AGENT_RUN_ID", "not-this-test");
            std::env::set_var("GOBBY_MANAGED_EXECUTION_ID", "not-this-test");
            std::env::set_var(crate::local_token::AGENT_API_TOKEN_ENV, "poison-token");
            std::env::set_var("GOBBY_DAEMON_URL", "http://127.0.0.1:9");
        }
        Self { _lock: lock, saved }
    }
}

impl Drop for PoisonedEnv {
    fn drop(&mut self) {
        // SAFETY: the lock remains held until after restoration completes.
        unsafe {
            for (name, value) in &self.saved {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}

fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/runtime_grants/golden")
}

fn load_golden(name: &str) -> (Vec<u8>, GrantBundle) {
    let raw = fs::read(golden_dir().join(name)).expect(name);
    let grant = serde_json::from_slice::<GrantBundle>(raw.trim_ascii()).expect("parse golden");
    (raw, grant)
}

fn fixture_grant(kind: PrincipalKind) -> GrantBundle {
    let (_, mut grant) = load_golden("direct_datastores.json");
    grant.principal.kind = kind;
    grant.principal.machine_id = MACHINE.into();
    grant.principal.project_id = PROJECT.into();
    grant.principal.session_id = Some("cli".into());
    if kind.is_managed() {
        grant.principal.execution_id = Some("exec-1".into());
    } else {
        grant.principal.execution_id = None;
    }
    grant.deployment.token = "cafebabedeadbeef".into();
    grant.issued_at = NOW - 100;
    grant.expires_at = NOW + 3_500;
    grant.schema_identity = expected_schema_identity();
    grant.api_contract = EXPECTED_API_CONTRACT;
    grant.config_revision = 7;
    grant.signature = "00".repeat(32);
    grant.with_checksum()
}

fn write_cache(harness: &Harness, grant: &GrantBundle, settings: Option<&CachedSettings>) {
    let path = interactive_cache_path(&harness.home, &grant.deployment.token, PROJECT, None);
    super::cache::persist_cache(&path, grant, settings).expect("write cache");
}

fn write_torn_two_file_cache(harness: &Harness, grant: &GrantBundle, settings: &CachedSettings) {
    let path = interactive_cache_path(&harness.home, &grant.deployment.token, PROJECT, None);
    write_grant_file(&path, grant).expect("write grant");
    fs::write(
        settings_cache_path(&path),
        serde_json::to_vec(settings).expect("settings json"),
    )
    .expect("tear");
}

fn write_binding_for(harness: &Harness, url: &str, token: &str) {
    write_binding(
        &harness.home,
        &TrustedBinding {
            endpoint: url.trim_end_matches('/').to_string(),
            deployment_token: token.to_string(),
        },
    )
    .expect("binding");
}

fn hmac_hex(key: &[u8], data: &[u8]) -> String {
    let pkey = openssl::pkey::PKey::hmac(key).expect("key");
    let mut signer =
        openssl::sign::Signer::new(openssl::hash::MessageDigest::sha256(), &pkey).expect("signer");
    signer.update(data).expect("update");
    let raw = signer.sign_to_vec().expect("sign");
    raw.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn b64url_decode(value: &str) -> Vec<u8> {
    let mut padded = value.replace('-', "+").replace('_', "/");
    while !padded.len().is_multiple_of(4) {
        padded.push('=');
    }
    openssl::base64::decode_block(&padded).expect("b64")
}

fn envelope_token(exp: i64, project_id: &str) -> String {
    let payload = json!({
        "exp": exp,
        "iat": exp - 60,
        "machine_id": MACHINE,
        "project_id": project_id,
        "session_id": "cli",
        "agent_run_id": "exec-1",
    });
    let encoded = openssl::base64::encode_block(payload.to_string().as_bytes())
        .replace('+', "-")
        .replace('/', "_")
        .trim_end_matches('=')
        .to_string();
    let sig = openssl::base64::encode_block(b"sig-bytes-for-tests-32!!!!!!!!!!!")
        .replace('+', "-")
        .replace('/', "_")
        .trim_end_matches('=')
        .to_string();
    format!("gobby-agent-v1.{encoded}.{sig}")
}

#[derive(Clone)]
enum Step {
    Challenge { valid: bool, token: String },
    Handshake { grant: Box<GrantBundle> },
    Config { revision: i64 },
    Reject { status: u16, body: String },
    Delayed { delay: Duration, step: Box<Step> },
}

struct Scripted {
    url: String,
    requests: thread::JoinHandle<Vec<String>>,
}

fn read_http(stream: &mut impl Read) -> String {
    let mut request = Vec::new();
    let mut chunk = [0_u8; 1024];
    loop {
        let read = match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => read,
            Err(_) => break,
        };
        request.extend_from_slice(&chunk[..read]);
        if let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            let header = String::from_utf8_lossy(&request[..header_end]);
            let content_length = header.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            });
            if let Some(length) = content_length {
                if request.len().saturating_sub(header_end + 4) >= length {
                    break;
                }
            } else {
                break;
            }
        }
    }
    String::from_utf8_lossy(&request).into_owned()
}

fn spawn_scripted(steps: Vec<Step>) -> Scripted {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let requests = thread::spawn(move || {
        let mut captured = Vec::new();
        for step in steps {
            // A delayed step answers only after its delay, as a daemon slowed by role DDL would.
            let (delay, step) = match step {
                Step::Delayed { delay, step } => (Some(delay), *step),
                step => (None, step),
            };
            let request = loop {
                let Ok((mut stream, _)) = listener.accept() else {
                    return captured;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let request = read_http(&mut stream);
                if request.contains("HTTP/") {
                    let (status, body) = match &step {
                        Step::Challenge { valid, token } => {
                            let nonce = request
                                .split("\"nonce\":\"")
                                .nth(1)
                                .and_then(|rest| rest.split('"').next())
                                .unwrap_or_default();
                            let proof = if *valid {
                                let body: serde_json::Value = serde_json::from_str(
                                    request.split("\r\n\r\n").nth(1).expect("body"),
                                )
                                .expect("challenge JSON");
                                if body["kind"] == "managed" {
                                    hmac_hex(token.as_bytes(), &b64url_decode(nonce))
                                } else {
                                    let proof_key = super::handshake::hmac_sha256(
                                        token.as_bytes(),
                                        b"gobby-interactive-proof-v1",
                                    )
                                    .expect("interactive proof key");
                                    hmac_hex(&proof_key, &b64url_decode(nonce))
                                }
                            } else {
                                "00".repeat(32)
                            };
                            (200, json!({"proof": proof}).to_string())
                        }
                        Step::Handshake { grant } => (
                            200,
                            json!({
                                "grant": serde_json::to_value(grant).expect("grant json"),
                                "deployment_token": grant.deployment.token,
                                "fencing_epoch": grant.deployment.fencing_epoch,
                            })
                            .to_string(),
                        ),
                        Step::Config { revision } => (
                            200,
                            json!({
                                "config_revision": revision,
                                "settings": {"ai.embeddings.model": "nomic"}
                            })
                            .to_string(),
                        ),
                        Step::Reject { status, body } => (*status, body.clone()),
                        Step::Delayed { .. } => unreachable!("delays are unwrapped above"),
                    };
                    if let Some(delay) = delay {
                        thread::sleep(delay);
                    }
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    break request;
                }
            };
            captured.push(request);
        }
        captured
    });
    Scripted { url, requests }
}

fn join(scripted: Scripted) -> Vec<String> {
    scripted.requests.join().expect("server")
}

fn has_header(request: &str, name: &str) -> bool {
    request.lines().any(|line| {
        line.split_once(':')
            .is_some_and(|(header, _)| header.eq_ignore_ascii_case(name))
    })
}

fn header_value(request: &str, name: &str) -> Option<String> {
    request.lines().find_map(|line| {
        line.split_once(':').and_then(|(header, value)| {
            header
                .eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
    })
}

#[test]
fn golden_vectors_match_python() {
    let mut files = 0;
    for entry in fs::read_dir(golden_dir()).expect("golden dir") {
        let entry = entry.expect("entry");
        if entry.path().extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        if entry.file_name() == "payload_skew_unknown_field.json" {
            continue;
        }
        files += 1;
        let raw = fs::read(entry.path()).expect("read");
        let grant: GrantBundle = serde_json::from_slice(raw.trim_ascii())
            .unwrap_or_else(|error| panic!("{}: {error}", entry.path().display()));
        let canonical = grant.model_dump_canonical().expect("canonical");
        assert!(canonical == raw, "{}", entry.path().display());
        verify_payload_checksum(&grant).expect("checksum");
    }
    assert!(files >= 3, "expected the 1.2 golden set");
}

#[test]
fn api_contract_gate() {
    let harness = Harness::new();
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.api_contract = 99;
    grant = grant.with_checksum();
    let path = harness.home.join("managed.json");
    write_grant_file(&path, &grant).expect("write");
    let mut request = harness.request(None);
    request.managed_bootstrap = Some(path.clone());
    let error = acquire_with(&request)
        .err()
        .unwrap_or_else(|| panic!("contract"));
    assert_eq!(
        error,
        GrantError::ApiContractMismatch {
            grant_contract: Some(99),
            binary_contract: EXPECTED_API_CONTRACT,
            source: Some(format!("managed grant file {}", path.display())),
        }
    );
    assert_eq!(error.cli_code(), "api_contract_mismatch");
    assert_eq!(error.exit_status(), 2);

    let old_client = golden_dir().join("old_client_new_grant.json");
    if old_client.exists() {
        let raw = fs::read(old_client).expect("old/new golden");
        let grant: GrantBundle = serde_json::from_slice(raw.trim_ascii()).expect("parse");
        assert_ne!(grant.api_contract, EXPECTED_API_CONTRACT);
        assert_eq!(
            validate_for_construction(
                &grant,
                &grant.principal.project_id,
                &grant.principal.machine_id,
                None,
                None,
                grant.principal.kind.is_managed()
            ),
            Err(GrantError::ApiContractMismatch {
                grant_contract: Some(grant.api_contract),
                binary_contract: EXPECTED_API_CONTRACT,
                source: None,
            })
        );
    } else {
        let (_, mut grant) = load_golden("direct_datastores.json");
        grant.api_contract = EXPECTED_API_CONTRACT + 1;
        grant = grant.with_checksum();
        assert_eq!(
            validate_for_construction(
                &grant,
                &grant.principal.project_id,
                &grant.principal.machine_id,
                None,
                None,
                false
            ),
            Err(GrantError::ApiContractMismatch {
                grant_contract: Some(grant.api_contract),
                binary_contract: EXPECTED_API_CONTRACT,
                source: None,
            })
        );
    }
}

#[test]
fn unknown_grant_field_with_matching_contract_is_payload_skew() {
    let grant = fixture_grant(PrincipalKind::Interactive);
    let mut value = serde_json::to_value(&grant).expect("json");
    value
        .as_object_mut()
        .expect("object")
        .insert("credential_generation".into(), json!(1));
    let raw = serde_json::to_vec(&value).expect("serialize");
    let error = parse_grant_json(&raw)
        .err()
        .unwrap_or_else(|| panic!("skew"));
    assert!(
        matches!(error, GrantError::PayloadSkew { .. }),
        "expected PayloadSkew"
    );
    assert_eq!(error.cli_code(), "payload_skew");
    assert_eq!(error.exit_status(), 2);
    assert!(
        error.to_string().starts_with("grant payload skew:"),
        "typed skew must wrap the serde dump"
    );
}

fn sorted_json(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map.into_iter().collect();
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key, sorted_json(value)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted_json).collect()),
        other => other,
    }
}

/// The fixture grant as wire JSON that also carries `capabilities.vision_extract`, with
/// the payload checksum recomputed over the edited payload so only the key can fail.
fn grant_json_with_image_extraction_capability(grant: &GrantBundle) -> Vec<u8> {
    let mut value = serde_json::to_value(grant).expect("json");
    value["capabilities"]
        .as_object_mut()
        .expect("capabilities")
        .insert("vision_extract".into(), json!({"mode": "daemon"}));
    let mut payload = value.clone();
    let object = payload.as_object_mut().expect("object");
    object.remove("payload_checksum");
    object.remove("signature");
    let canonical = serde_json::to_vec(&sorted_json(payload)).expect("canonical");
    value["payload_checksum"] = json!(hex_encode(&sha256(&canonical)));
    serde_json::to_vec(&value).expect("serialize")
}

#[test]
fn image_extraction_capability_with_matching_contract_is_payload_skew() {
    let raw =
        grant_json_with_image_extraction_capability(&fixture_grant(PrincipalKind::Interactive));
    let error = parse_grant_json(&raw)
        .err()
        .unwrap_or_else(|| panic!("a grant carrying vision_extract must not parse"));
    let GrantError::PayloadSkew { detail } = &error else {
        panic!("expected PayloadSkew, got {error:?}");
    };
    assert!(
        detail.contains("vision_extract"),
        "the skew must name the refused capability: {detail}"
    );
    assert_eq!(error.cli_code(), "payload_skew");
}

#[test]
fn wrong_api_contract_parses_to_enriched_mismatch() {
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.api_contract = 99;
    grant = grant.with_checksum();
    let raw = serde_json::to_vec(&grant).expect("serialize");
    let error = parse_grant_json(&raw)
        .err()
        .unwrap_or_else(|| panic!("mismatch"));
    assert_eq!(
        error,
        GrantError::ApiContractMismatch {
            grant_contract: Some(99),
            binary_contract: EXPECTED_API_CONTRACT,
            source: None,
        }
    );
    assert_eq!(
        error.to_string(),
        format!(
            "grant api contract 99 does not match this binary's supported contract {}",
            EXPECTED_API_CONTRACT
        )
    );
    assert_eq!(error.cli_code(), "api_contract_mismatch");
    assert_eq!(error.exit_status(), 2);
}

#[test]
fn absent_api_contract_parses_to_enriched_mismatch() {
    let grant = fixture_grant(PrincipalKind::Interactive);
    let mut value = serde_json::to_value(&grant).expect("json");
    value
        .as_object_mut()
        .expect("object")
        .remove("api_contract");
    let raw = serde_json::to_vec(&value).expect("serialize");
    let error = parse_grant_json(&raw)
        .err()
        .unwrap_or_else(|| panic!("absent"));
    assert_eq!(
        error,
        GrantError::ApiContractMismatch {
            grant_contract: None,
            binary_contract: EXPECTED_API_CONTRACT,
            source: None,
        }
    );
    assert_eq!(
        error.to_string(),
        format!(
            "grant api contract unknown does not match this binary's supported contract {}",
            EXPECTED_API_CONTRACT
        )
    );
    assert_eq!(error.cli_code(), "api_contract_mismatch");
    assert_eq!(error.exit_status(), 2);
}

#[test]
fn schema_mismatch_refuses_construction() {
    let harness = Harness::new();
    let mut grant = fixture_grant(PrincipalKind::AgentRun);
    grant.schema_identity.baseline_version += 1;
    let grant_version = grant.schema_identity.latest_version;
    let binary_version = expected_schema_identity().latest_version;
    grant = grant.with_checksum();
    let path = harness.home.join("managed.json");
    write_grant_file(&path, &grant).expect("write");
    let mut request = harness.request(None);
    request.managed_bootstrap = Some(path.clone());
    let error = acquire_with(&request)
        .err()
        .unwrap_or_else(|| panic!("schema"));
    assert_eq!(
        error,
        GrantError::SchemaMismatch {
            grant_version,
            binary_version,
        }
    );
}

#[test]
fn stale_cached_schema_rehandshakes_when_reachable() {
    let harness = Harness::new();
    let mut cached = fixture_grant(PrincipalKind::Interactive);
    cached.deployment.token = deployment_token(&harness.home);
    cached.schema_identity.latest_version -= 1;
    cached = cached.with_checksum();
    write_cache(&harness, &cached, None);
    write_binding_for(&harness, "http://127.0.0.1:1", &cached.deployment.token);

    let mut fresh = fixture_grant(PrincipalKind::Interactive);
    fresh.deployment.token = cached.deployment.token.clone();
    fresh = fresh.with_checksum();
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(fresh.clone()),
        },
        Step::Config {
            revision: fresh.config_revision,
        },
    ]);
    write_binding_for(&harness, &scripted.url, &fresh.deployment.token);
    let acquired = acquire_with(&harness.request(Some(scripted.url.clone()))).expect("rehandshake");
    let _ = join(scripted);
    assert_eq!(acquired.source, GrantSource::Handshake);
    assert_eq!(acquired.bundle.schema_identity, expected_schema_identity());
}

#[test]
fn rehandshake_waits_only_the_cached_handshake_bound() {
    // With no caller deadline, the handshake wait comes from the project's cached runtime
    // settings. A daemon slower than that bound is a timeout, not a long block.
    let harness = Harness::new();
    let mut cached = fixture_grant(PrincipalKind::Interactive);
    cached.deployment.token = deployment_token(&harness.home);
    cached = cached.with_checksum();
    let settings = CachedSettings {
        config_revision: cached.config_revision,
        settings: [(
            "runtime_handshake_timeout_seconds".to_string(),
            "1".to_string(),
        )]
        .into_iter()
        .collect(),
    };
    write_cache(&harness, &cached, Some(&settings));

    let scripted = spawn_scripted(vec![
        Step::Delayed {
            delay: Duration::from_secs(2),
            step: Box::new(Step::Challenge {
                valid: true,
                token: TOKEN.into(),
            }),
        },
        Step::Handshake {
            grant: Box::new(cached.clone()),
        },
        Step::Config {
            revision: cached.config_revision,
        },
    ]);
    write_binding_for(&harness, &scripted.url, &cached.deployment.token);
    let mut request = harness.request(Some(scripted.url.clone()));
    request.deadline = None;
    let started = Instant::now();
    let outcome = rehandshake(&request);
    // The script thread is not joined: after a timeout it waits on an accept that never comes.
    assert_eq!(
        outcome.err(),
        Some(GrantError::Timeout),
        "a 1 s cached bound must time out a 2 s challenge"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the timeout must come from the 1 s bound, not the slow daemon"
    );
}

#[test]
fn stale_cached_schema_stays_mismatch_offline() {
    let harness = Harness::new();
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.deployment.token = deployment_token(&harness.home);
    grant.schema_identity.latest_version -= 1;
    let grant_version = grant.schema_identity.latest_version;
    let binary_version = expected_schema_identity().latest_version;
    grant = grant.with_checksum();
    write_cache(&harness, &grant, None);
    write_binding_for(&harness, "http://127.0.0.1:1", &grant.deployment.token);
    let error = acquire_with(&harness.request(Some("http://127.0.0.1:1".into())))
        .err()
        .unwrap_or_else(|| panic!("offline"));
    assert_eq!(
        error,
        GrantError::SchemaMismatch {
            grant_version,
            binary_version,
        }
    );
}

#[test]
fn corrupt_grant_refused_offline() {
    // A corrupt interactive cache is never a credential source: it degrades
    // to a cache miss (discarding the file), which offline means the daemon
    // is required for a fresh handshake.
    let harness = Harness::new();
    let grant = fixture_grant(PrincipalKind::Interactive);
    write_binding_for(&harness, "http://127.0.0.1:1", &grant.deployment.token);
    let path = interactive_cache_path(&harness.home, &grant.deployment.token, PROJECT, None);
    write_grant_file(&path, &grant).expect("write");
    let mut raw = fs::read(&path).expect("read");
    raw[0] ^= 0x01;
    fs::write(&path, raw).expect("corrupt payload");
    let error = acquire_with(&harness.request(Some("http://127.0.0.1:1".into())))
        .err()
        .unwrap_or_else(|| panic!("payload"));
    assert_eq!(error, GrantError::DaemonRequired);
    assert!(!path.exists(), "undeserializable cache must be discarded");

    write_grant_file(&path, &grant).expect("rewrite");
    let mut parsed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    parsed["payload_checksum"] = json!("ff".repeat(32));
    fs::write(&path, serde_json::to_vec(&parsed).unwrap()).unwrap();
    let error = acquire_with(&harness.request(Some("http://127.0.0.1:1".into())))
        .err()
        .unwrap_or_else(|| panic!("checksum"));
    assert_eq!(error, GrantError::DaemonRequired);
    assert!(
        !path.exists(),
        "checksum-mismatched cache must be discarded"
    );
}

#[test]
fn checksum_mismatched_cache_rehandshakes_and_rewrites_valid_cache() {
    let harness = Harness::new();
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.deployment.token = deployment_token(&harness.home);
    grant.config_revision = 2;
    grant = grant.with_checksum();
    let path = interactive_cache_path(&harness.home, &grant.deployment.token, PROJECT, None);
    write_grant_file(&path, &grant).expect("write");
    let mut parsed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    parsed["payload_checksum"] = json!("ff".repeat(32));
    fs::write(&path, serde_json::to_vec(&parsed).unwrap()).unwrap();

    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(grant.clone()),
        },
        Step::Config { revision: 2 },
    ]);
    write_binding_for(&harness, &scripted.url, &grant.deployment.token);
    let acquired = acquire_with(&harness.request(Some(scripted.url.clone()))).expect("rehandshake");
    let _ = join(scripted);
    assert_eq!(acquired.source, GrantSource::Handshake);
    match super::cache::inspect_cache_pair(&path).expect("rewritten cache must parse") {
        Some(_) => {}
        None => panic!("handshake must rewrite a valid cache"),
    }
}

#[test]
fn undeserializable_cache_rehandshakes_and_rewrites_valid_cache() {
    let harness = Harness::new();
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.deployment.token = deployment_token(&harness.home);
    grant.config_revision = 2;
    grant = grant.with_checksum();
    let path = interactive_cache_path(&harness.home, &grant.deployment.token, PROJECT, None);
    fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    fs::write(&path, b"{ not json ").expect("write");

    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(grant.clone()),
        },
        Step::Config { revision: 2 },
    ]);
    write_binding_for(&harness, &scripted.url, &grant.deployment.token);
    let acquired = acquire_with(&harness.request(Some(scripted.url.clone()))).expect("rehandshake");
    let _ = join(scripted);
    assert_eq!(acquired.source, GrantSource::Handshake);
    match super::cache::inspect_cache_pair(&path).expect("rewritten cache must parse") {
        Some(_) => {}
        None => panic!("handshake must rewrite a valid cache"),
    }
}

#[test]
fn inspect_is_non_authorizing() {
    let harness = Harness::new();
    assert!(matches!(
        inspect_cached_grant_at(
            &harness.project_root,
            Some(&harness.home),
            Some("http://127.0.0.1:60887"),
            Some(NOW)
        ),
        CachedGrantInspection::Absent
    ));
    let grant = fixture_grant(PrincipalKind::Interactive);
    write_binding_for(&harness, "http://127.0.0.1:60887", &grant.deployment.token);
    write_cache(&harness, &grant, None);
    let inspected = inspect_cached_grant_at(
        &harness.project_root,
        Some(&harness.home),
        Some("http://127.0.0.1:60887"),
        Some(NOW),
    );
    assert!(matches!(inspected, CachedGrantInspection::Valid { .. }));
    let debug = format!("{inspected:?}");
    assert!(!debug.contains("postgresql://"));
    assert!(!debug.contains("falkor-secret"));
    assert!(!debug.contains("qdrant-secret"));

    let mut expiring = grant.clone();
    expiring.issued_at = NOW - 100;
    expiring.expires_at = NOW + 10;
    expiring = expiring.with_checksum();
    write_cache(&harness, &expiring, None);
    assert!(matches!(
        inspect_cached_grant_at(
            &harness.project_root,
            Some(&harness.home),
            Some("http://127.0.0.1:60887"),
            Some(NOW)
        ),
        CachedGrantInspection::Expiring { .. }
    ));

    let mut expired = grant;
    expired.expires_at = NOW - 1;
    expired = expired.with_checksum();
    write_cache(&harness, &expired, None);
    assert!(matches!(
        inspect_cached_grant_at(
            &harness.project_root,
            Some(&harness.home),
            Some("http://127.0.0.1:60887"),
            Some(NOW)
        ),
        CachedGrantInspection::Expired { .. }
    ));
}

#[test]
fn outage_window_semantics() {
    let harness = Harness::new();
    let grant = fixture_grant(PrincipalKind::Interactive);
    write_binding_for(&harness, "http://127.0.0.1:1", &grant.deployment.token);
    write_cache(&harness, &grant, None);
    let acquired =
        acquire_with(&harness.request(Some("http://127.0.0.1:1".into()))).expect("cached");
    assert!(acquired.permits_datastore());
    assert!(!acquired.permits_ai());

    let mut expired = grant;
    expired.expires_at = NOW - 1;
    expired = expired.with_checksum();
    write_cache(&harness, &expired, None);
    let error = acquire_with(&harness.request(Some("http://127.0.0.1:1".into())))
        .err()
        .unwrap_or_else(|| panic!("expired"));
    assert_eq!(error, GrantError::DaemonRequired);
}

#[test]
fn managed_grant_never_overwrites_interactive_cache() {
    let harness = Harness::new();
    let interactive = fixture_grant(PrincipalKind::Interactive);
    write_binding_for(
        &harness,
        "http://127.0.0.1:1",
        &interactive.deployment.token,
    );
    write_cache(&harness, &interactive, None);
    let cache_path =
        interactive_cache_path(&harness.home, &interactive.deployment.token, PROJECT, None);
    let before = fs::read(&cache_path).expect("before");

    let mut managed = fixture_grant(PrincipalKind::AgentRun);
    managed.deployment.token = interactive.deployment.token.clone();
    managed = managed.with_checksum();
    let managed_path = harness.home.join("agent-grant.json");
    write_grant_file(&managed_path, &managed).expect("managed");
    let mut request = harness.request(Some("http://127.0.0.1:1".into()));
    request.managed_bootstrap = Some(managed_path.clone());
    let acquired = acquire_with(&request).expect("managed");
    assert_eq!(acquired.source, GrantSource::ManagedFile);
    assert_eq!(acquired.bundle.principal.kind, PrincipalKind::AgentRun);
    assert!(fs::read(&cache_path).expect("after") == before);
}

#[test]
fn remote_endpoint_refused_before_auth() {
    let harness = Harness::new();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let error = acquire_with(&harness.request(Some(format!("http://example.com:{port}"))))
        .err()
        .unwrap_or_else(|| panic!("remote"));
    assert_eq!(error, GrantError::RemoteEndpoint);
}

#[test]
fn managed_without_bootstrap_rejects_interactive_cache_hit() {
    for coherent in [false, true] {
        for (execution_id, envelope) in [(true, false), (false, true), (true, true)] {
            let harness = Harness::new();
            let grant = fixture_grant(PrincipalKind::Interactive);
            write_binding_for(&harness, UNREACHABLE_DAEMON_URL, &grant.deployment.token);
            let settings = CachedSettings {
                config_revision: grant.config_revision,
                settings: Default::default(),
            };
            write_cache(&harness, &grant, coherent.then_some(&settings));
            let path =
                interactive_cache_path(&harness.home, &grant.deployment.token, PROJECT, None);
            let before = fs::read(&path).expect("cache bytes");
            let mut request = harness.request(None);
            let interactive = acquire_with(&request).expect("interactive cache control");
            assert_eq!(interactive.source, GrantSource::Cache);
            // A directory at the lock-file path makes any lock attempt fail.
            let lock_blocker = harness.home.join("grants/.acquire.lock");
            fs::create_dir(&lock_blocker).expect("lock blocker");
            request.expected_execution_id = execution_id.then(|| "exec-1".into());
            request.managed_envelope = envelope.then(|| envelope_token(NOW + 60, PROJECT));

            let acquired = acquire_with(&request);
            assert!(
                matches!(acquired, Err(GrantError::ManagedCapabilityMissing)),
                "managed request must not consume interactive cache"
            );
            assert_eq!(fs::read(&path).expect("unchanged cache"), before);
            assert!(lock_blocker.is_dir());
        }
    }
}

#[test]
fn managed_without_bootstrap_rehandshake_fails_before_shared_cache_access() {
    let harness = Harness::new();
    // A file where the shared-cache directory belongs makes any lock/persist
    // attempt fail, independently of filesystem permission semantics.
    fs::write(harness.home.join("grants"), b"unavailable shared cache").expect("cache blocker");
    let mut request = harness.request(None);
    request.expected_execution_id = Some("exec-1".into());
    request.managed_envelope = Some(envelope_token(NOW + 60, PROJECT));
    assert!(matches!(
        acquire_with(&request),
        Err(GrantError::ManagedCapabilityMissing)
    ));
    assert!(matches!(
        rehandshake(&request),
        Err(GrantError::ManagedCapabilityMissing)
    ));
    assert_eq!(
        fs::read(harness.home.join("grants")).expect("cache blocker preserved"),
        b"unavailable shared cache"
    );
}

#[test]
fn concurrent_acquires_share_one_slow_handshake() {
    let harness = std::sync::Arc::new(Harness::new());
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.deployment.token = deployment_token(&harness.home);
    grant = grant.with_checksum();
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(grant.clone()),
        },
        Step::Config {
            revision: grant.config_revision,
        },
    ]);
    let url = scripted.url.clone();
    let mut handles = Vec::new();
    for _ in 0..4 {
        let harness = std::sync::Arc::clone(&harness);
        let url = url.clone();
        handles.push(thread::spawn(move || {
            let mut request = harness.request(Some(url));
            // Lock stamps are whole seconds, so the harness's 200ms threshold lets a
            // waiter break the live handshake lock at the next second boundary and
            // dial the exhausted script.
            request.stale_lock_after = Some(Duration::from_secs(30));
            acquire_with(&request).map(|acquired| acquired.source)
        }));
    }
    let mut sources = Vec::new();
    let mut errors = Vec::new();
    for handle in handles {
        match handle.join().expect("acquire thread") {
            Ok(source) => sources.push(source),
            Err(error) => errors.push(error),
        }
    }
    assert!(
        errors.is_empty(),
        "concurrent acquires failed: {errors:?}; successes: {sources:?}"
    );
    assert!(
        sources.contains(&GrantSource::Handshake),
        "one caller performs the handshake: {sources:?}"
    );
    assert!(
        sources
            .iter()
            .filter(|source| **source == GrantSource::Cache)
            .count()
            >= 3,
        "the other callers reuse that grant: {sources:?}"
    );
    let requests = join(scripted);
    assert_eq!(requests.len(), 3, "one handshake, not one per caller");
}

#[test]
fn substituted_listener_gets_no_bearer() {
    let harness = Harness::new();
    let scripted = spawn_scripted(vec![Step::Challenge {
        valid: false,
        token: TOKEN.into(),
    }]);
    let url = scripted.url.clone();
    let error = acquire_with(&harness.request(Some(url)))
        .err()
        .unwrap_or_else(|| panic!("proof"));
    assert!(matches!(error, GrantError::Malformed(_)));
    let requests = join(scripted);
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("POST /api/runtime/handshake/challenge"));
    assert!(!has_header(&requests[0], AUTHORIZATION_HEADER));
    assert!(load_binding(&harness.home, &requests[0]).is_none());
}

#[test]
fn acquire_resolves_managed_then_cache_then_handshake() {
    let harness = Harness::new();
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.deployment.token = deployment_token(&harness.home);
    grant = grant.with_checksum();
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(grant.clone()),
        },
        Step::Config {
            revision: grant.config_revision,
        },
    ]);
    let acquired = acquire_with(&harness.request(Some(scripted.url.clone()))).expect("handshake");
    assert_eq!(acquired.source, GrantSource::Handshake);
    write_binding_for(&harness, "http://127.0.0.1:1", &grant.deployment.token);
    let _ = join(scripted);
    let cache = interactive_cache_path(&harness.home, &grant.deployment.token, PROJECT, None);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&cache).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let cached = acquire_with(&harness.request(Some("http://127.0.0.1:1".into()))).expect("cache");
    assert_eq!(cached.source, GrantSource::Cache);

    let managed = fixture_grant(PrincipalKind::ToolChat);
    let managed_path = harness.home.join("tool.json");
    write_grant_file(&managed_path, &managed).expect("managed");
    let mut request = harness.request(Some("http://127.0.0.1:1".into()));
    request.managed_bootstrap = Some(managed_path.clone());
    let acquired = acquire_with(&request).expect("managed");
    assert_eq!(acquired.source, GrantSource::ManagedFile);
}

fn mark_as_worktree(harness: &Harness, parent_root: &Path) -> String {
    fs::write(
        harness.project_root.join(".gobby").join("project.json"),
        format!(r#"{{"id":"{PROJECT}","name":"test"}}"#),
    )
    .expect("worktree project json");
    fs::write(
        harness.project_root.join(".gobby").join("isolation.json"),
        format!(
            r#"{{"parent_project_path":"{}","parent_project_id":"{PROJECT}"}}"#,
            parent_root.display()
        ),
    )
    .expect("worktree isolation json");
    crate::project::code_index_id_for_root(&harness.project_root)
}

#[test]
fn worktree_handshake_sends_overlay_and_caches_under_it() {
    let harness = Harness::new();
    let parent = tempfile::tempdir().expect("parent");
    let overlay = mark_as_worktree(&harness, parent.path());
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.deployment.token = deployment_token(&harness.home);
    grant.principal.code_overlay_project_id = Some(overlay.clone());
    grant = grant.with_checksum();
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(grant.clone()),
        },
        Step::Config {
            revision: grant.config_revision,
        },
    ]);
    let acquired = acquire_with(&harness.request(Some(scripted.url.clone()))).expect("handshake");
    assert_eq!(acquired.source, GrantSource::Handshake);
    assert_eq!(
        acquired.bundle.principal.code_overlay_project_id.as_deref(),
        Some(overlay.as_str())
    );
    let requests = join(scripted);
    let handshake = requests
        .iter()
        .find(|request| request.contains("POST /api/runtime/handshake HTTP"))
        .expect("handshake request");
    assert!(
        handshake.contains(&format!("\"code_overlay_project_id\":\"{overlay}\"")),
        "handshake body must name the overlay: {handshake}"
    );
    // Interactive handshakes carry no managed identity headers.
    assert!(!has_header(handshake, CALLER_PROJECT_HEADER));
    assert!(!has_header(handshake, SESSION_HEADER));
    assert!(!has_header(handshake, AGENT_RUN_HEADER));
    assert!(!has_header(handshake, MANAGED_EXECUTION_HEADER));
    let overlay_cache = interactive_cache_path(
        &harness.home,
        &grant.deployment.token,
        PROJECT,
        Some(&overlay),
    );
    assert!(
        overlay_cache.is_file(),
        "overlay grant cached under its own name"
    );
    assert!(
        !interactive_cache_path(&harness.home, &grant.deployment.token, PROJECT, None).exists(),
        "main checkout cache must stay untouched"
    );
    write_binding_for(&harness, "http://127.0.0.1:1", &grant.deployment.token);
    let cached = acquire_with(&harness.request(Some("http://127.0.0.1:1".into()))).expect("cache");
    assert_eq!(cached.source, GrantSource::Cache);
}

fn interactive_handshake_body(harness: &Harness, session_id: Option<&str>) -> String {
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.deployment.token = deployment_token(&harness.home);
    grant = grant.with_checksum();
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(grant.clone()),
        },
        Step::Config {
            revision: grant.config_revision,
        },
    ]);
    let mut request = harness.request(Some(scripted.url.clone()));
    request.session_id = session_id.map(ToOwned::to_owned);
    acquire_with(&request).expect("handshake");
    let requests = join(scripted);
    requests
        .iter()
        .find(|request| request.contains("POST /api/runtime/handshake HTTP"))
        .expect("handshake request")
        .clone()
}

#[test]
fn interactive_handshake_presents_the_real_session_id() {
    let harness = Harness::new();
    let session = "0a80e7a4-6f6e-4b7a-9d3e-2f1c5b7a9c11";
    let handshake = interactive_handshake_body(&harness, Some(session));
    assert!(
        handshake.contains(&format!("\"session_id\":\"{session}\"")),
        "handshake body must carry the caller's session id: {handshake}"
    );
}

#[test]
fn interactive_handshake_without_session_sends_null_not_a_minted_id() {
    for absent in [None, Some("not-a-uuid")] {
        let handshake = interactive_handshake_body(&Harness::new(), absent);
        assert!(
            handshake.contains("\"session_id\":null"),
            "a missing or invalid session must be presented as null, never fabricated: {handshake}"
        );
    }
}

#[test]
fn main_checkout_handshake_omits_overlay() {
    let harness = Harness::new();
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.deployment.token = deployment_token(&harness.home);
    grant = grant.with_checksum();
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(grant.clone()),
        },
        Step::Config {
            revision: grant.config_revision,
        },
    ]);
    acquire_with(&harness.request(Some(scripted.url.clone()))).expect("handshake");
    let requests = join(scripted);
    let handshake = requests
        .iter()
        .find(|request| request.contains("POST /api/runtime/handshake HTTP"))
        .expect("handshake request");
    assert!(!handshake.contains("code_overlay_project_id"));
}

#[test]
fn cached_grant_with_foreign_overlay_is_rejected() {
    let harness = Harness::new();
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.principal.code_overlay_project_id = Some("bee23f80-d127-5e8f-9dd1-30670378e19a".into());
    grant = grant.with_checksum();
    write_binding_for(&harness, "http://127.0.0.1:1", &grant.deployment.token);
    write_cache(&harness, &grant, None);
    let error = acquire_with(&harness.request(Some("http://127.0.0.1:1".into())))
        .err()
        .unwrap_or_else(|| panic!("overlay grant must not serve the main checkout"));
    assert!(
        matches!(&error, GrantError::Malformed(reason) if reason.contains("overlay")),
        "overlay grant must fail closed"
    );
}

#[test]
fn renewal_is_non_blocking_past_half_ttl() {
    let harness = Harness::new();
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.issued_at = NOW - 100;
    grant.expires_at = NOW + 10;
    grant = grant.with_checksum();
    write_binding_for(&harness, "http://127.0.0.1:9", &grant.deployment.token);
    write_cache(&harness, &grant, None);
    let lock = grant_lock_path(&interactive_cache_path(
        &harness.home,
        &grant.deployment.token,
        PROJECT,
        None,
    ));
    let _held = try_lock(&lock).expect("lock").expect("held");
    let started = Instant::now();
    let acquired =
        acquire_with(&harness.request(Some("http://127.0.0.1:9".into()))).expect("serve");
    assert!(started.elapsed() < Duration::from_millis(400));
    assert_eq!(acquired.bundle.expires_at, grant.expires_at);
}

#[test]
fn past_half_ttl_grant_waits_for_the_acquire_lock() {
    let harness = Harness::new();
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.issued_at = NOW - 100;
    grant.expires_at = NOW + 10;
    grant = grant.with_checksum();
    let settings = CachedSettings {
        config_revision: grant.config_revision,
        settings: Default::default(),
    };
    write_binding_for(&harness, "http://127.0.0.1:9", &grant.deployment.token);
    write_cache(&harness, &grant, Some(&settings));
    let lock_path = harness.home.join("grants").join(".acquire.lock");
    let _held = try_lock(&lock_path).expect("lock").expect("held");
    let mut request = harness.request(Some("http://127.0.0.1:9".into()));
    request.deadline = Some(Duration::from_millis(300));
    request.stale_lock_after = Some(Duration::from_secs(30));
    let started = Instant::now();
    let result = acquire_with(&request);
    assert!(
        started.elapsed() >= Duration::from_millis(250),
        "past-half grant returned without waiting on the acquire lock"
    );
    assert!(result.is_err());
}

#[test]
fn proactive_renewal_refreshes_when_lock_owned() {
    let harness = Harness::new();
    let mut cached = fixture_grant(PrincipalKind::Interactive);
    cached.issued_at = NOW - 100;
    cached.expires_at = NOW + 10;
    cached.deployment.token = deployment_token(&harness.home);
    cached = cached.with_checksum();
    let mut fresh = cached.clone();
    fresh.expires_at = NOW + 3_000;
    fresh = fresh.with_checksum();
    write_binding_for(&harness, "http://127.0.0.1:1", &cached.deployment.token);
    write_cache(&harness, &cached, None);
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(fresh.clone()),
        },
        Step::Config {
            revision: fresh.config_revision,
        },
    ]);
    write_binding_for(&harness, &scripted.url, &cached.deployment.token);
    let acquired = acquire_with(&harness.request(Some(scripted.url.clone()))).expect("renew");
    assert_eq!(acquired.bundle.expires_at, fresh.expires_at);
    let requests = join(scripted);
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.contains("POST /api/runtime/handshake HTTP"))
            .count(),
        1
    );
}

#[test]
fn handshake_retries_once_on_stale_epoch() {
    let harness = Harness::new();
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.deployment.token = deployment_token(&harness.home);
    grant = grant.with_checksum();
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Reject {
            status: 409,
            body: "stale_epoch".into(),
        },
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(grant.clone()),
        },
        Step::Config {
            revision: grant.config_revision,
        },
    ]);
    let acquired = acquire_with(&harness.request(Some(scripted.url.clone()))).expect("retry");
    assert!(acquired.bundle.deployment.token == grant.deployment.token);
    let requests = join(scripted);
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.contains("POST /api/runtime/handshake HTTP"))
            .count(),
        2
    );
}

#[test]
fn handshake_401_surfaces_the_daemon_rejection_code() {
    let harness = Harness::new();
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Reject {
            status: 401,
            body: json!({"error": "Request rejected", "code": "identity_mismatch"}).to_string(),
        },
    ]);
    let error = acquire_with(&harness.request(Some(scripted.url.clone())))
        .err()
        .unwrap_or_else(|| panic!("typed 401"));
    assert_eq!(error, GrantError::Unauthorized("identity_mismatch".into()));
    join(scripted);
}

#[test]
fn presentation_http_classifies_typed_daemon_codes() {
    assert!(
        GrantError::from_presentation_http(409, "stale_epoch")
            .is_some_and(|error| error.is_retryable_presentation())
    );
    assert!(
        GrantError::from_presentation_http(403, r#"{"code":"invalid_signature"}"#)
            .is_some_and(|error| error.is_retryable_presentation())
    );
    assert_eq!(
        GrantError::from_presentation_http(403, r#"{"code":"revoked","error":"revoked"}"#),
        Some(GrantError::Revoked)
    );
    for code in ["expired", "capability_expired"] {
        let body = json!({"error": "Request rejected", "code": code}).to_string();
        assert_eq!(
            GrantError::from_presentation_http(401, &body),
            Some(GrantError::Expired),
            "{code}"
        );
        assert!(GrantError::Expired.is_retryable_presentation(), "{code}");
    }
    let run_inactive = json!({"error": "Request rejected", "code": "run_inactive"}).to_string();
    assert_eq!(
        GrantError::from_presentation_http(401, &run_inactive),
        Some(GrantError::Unauthorized("run_inactive".into()))
    );
    // Only the typed code classifies; a 401 without one is still named, not expiry.
    for body in ["", "grant expired"] {
        assert_eq!(
            GrantError::from_presentation_http(401, body),
            Some(GrantError::Unauthorized("unspecified".into())),
            "{body:?}"
        );
    }
    assert!(GrantError::from_presentation_http(403, "revoked").is_none());
    assert!(GrantError::from_presentation_http(200, r#"{"code":"revoked"}"#).is_none());
    assert_eq!(
        GrantError::from_presentation_http(
            403,
            r#"{"code":"claims_mismatch","error":"claims_mismatch","message":"managed principal binding is revoked or expired"}"#
        ),
        Some(GrantError::Unauthorized(
            "managed principal binding is revoked or expired".into()
        ))
    );
}

#[test]
fn hmac_sha256_rejects_empty_key() {
    let error = super::handshake::hmac_sha256(b"", b"nonce")
        .err()
        .unwrap_or_else(|| panic!("empty key"));
    assert!(matches!(error, GrantError::Malformed(_)));
}

#[test]
fn expected_schema_identity_tracks_catalog_head() {
    let packaged: GrantSchemaIdentity = serde_json::from_str(include_str!(
        "../../../../src/gobby/storage/schema_expected_identity.json"
    ))
    .expect("packaged schema identity must parse");
    assert_eq!(expected_schema_identity(), packaged);
}

#[test]
fn newer_generation_falls_back_to_fencing_epoch() {
    let mut existing = fixture_grant(PrincipalKind::Interactive);
    existing.capabilities.postgres = PostgresCapability::Unavailable {};
    existing.deployment.fencing_epoch = 4;
    let mut incoming = existing.clone();
    incoming.deployment.fencing_epoch = 3;
    assert!(!super::cache::newer_generation(Some(&existing), &incoming));
    incoming.deployment.fencing_epoch = 4;
    assert!(super::cache::newer_generation(Some(&existing), &incoming));
    incoming.deployment.fencing_epoch = 5;
    assert!(super::cache::newer_generation(Some(&existing), &incoming));
    assert!(super::cache::newer_generation(None, &incoming));
}

#[cfg(unix)]
#[test]
fn write_grant_file_creates_owner_only_mode() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("grant.json");
    write_grant_file(&path, &fixture_grant(PrincipalKind::Interactive)).expect("write");
    let mode = fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn concurrent_renewal_refuses_downgrade() {
    let harness = Harness::new();
    let mut current = fixture_grant(PrincipalKind::Interactive);
    if let PostgresCapability::Direct {
        credential_generation,
        ..
    } = &mut current.capabilities.postgres
    {
        *credential_generation = 5;
    }
    current = current.with_checksum();
    write_binding_for(&harness, "http://127.0.0.1:1", &current.deployment.token);
    write_cache(&harness, &current, None);
    let path = interactive_cache_path(&harness.home, &current.deployment.token, PROJECT, None);

    let mut older = current.clone();
    if let PostgresCapability::Direct {
        credential_generation,
        ..
    } = &mut older.capabilities.postgres
    {
        *credential_generation = 4;
    }
    older = older.with_checksum();
    assert!(!super::cache::newer_generation(Some(&current), &older));

    let mut newer = current.clone();
    if let PostgresCapability::Direct {
        credential_generation,
        ..
    } = &mut newer.capabilities.postgres
    {
        *credential_generation = 6;
    }
    newer = newer.with_checksum();
    write_grant_file(&path, &newer).expect("newer wins");
    let loaded = load_grant_file(&path).expect("load");
    assert_eq!(loaded.credential_generation(), Some(6));
}

#[test]
fn bounded_renewal_contention() {
    let harness = Harness::new();
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.expires_at = NOW - 1;
    grant = grant.with_checksum();
    let listener = TcpListener::bind("127.0.0.1:0").expect("reachable daemon");
    let url = format!("http://{}", listener.local_addr().unwrap());
    write_binding_for(&harness, &url, &grant.deployment.token);
    write_cache(&harness, &grant, None);
    let lock_path = grant_lock_path(&interactive_cache_path(
        &harness.home,
        &grant.deployment.token,
        PROJECT,
        None,
    ));
    let _held = try_lock(&lock_path).expect("lock").expect("held");
    let mut request = harness.request(Some(url));
    // The deadline also caps the reachability probe, which acquisition.rs budgets as
    // `REACHABILITY_PROBE.min(remaining)`. Leave the probe its full 150ms: starve it and
    // the loopback connect misses under load, `reachable()` returns false, and acquire
    // fails with `DaemonRequired` before ever reaching the lock wait asserted below.
    request.deadline = Some(Duration::from_millis(500));
    let error = acquire_with(&request)
        .err()
        .unwrap_or_else(|| panic!("timeout"));
    assert_eq!(error, GrantError::Timeout);
    drop(listener);

    drop(_held);
    fs::write(&lock_path, "1\n1\n").expect("stale lock");
    let mut fresh = grant.clone();
    fresh.expires_at = NOW + 3_000;
    fresh = fresh.with_checksum();
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(fresh.clone()),
        },
        Step::Config {
            revision: fresh.config_revision,
        },
    ]);
    let mut request = harness.request(Some(scripted.url.clone()));
    request.stale_lock_after = Some(Duration::from_secs(0));
    let acquired = acquire_with(&request).expect("stale takeover");
    assert!(!acquired.bundle.is_expired(NOW));
    let _ = join(scripted);
}

#[test]
fn endpoint_deployment_binding() {
    let harness = Harness::new();
    let derived = deployment_token(&harness.home);
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.deployment.token = derived.clone();
    grant = grant.with_checksum();
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(grant.clone()),
        },
        Step::Config {
            revision: grant.config_revision,
        },
    ]);
    acquire_with(&harness.request(Some(scripted.url.clone()))).expect("bind");
    let _ = join(scripted);
    let binding = load_binding(&harness.home, "http://127.0.0.1:60887");
    assert!(binding.is_none() || binding.unwrap().deployment_token == derived);

    let mut other = grant.clone();
    other.deployment.token = "0123456789abcdef".into();
    other = other.with_checksum();
    write_cache(&harness, &other, None);
    write_binding_for(&harness, "http://127.0.0.1:1", "0123456789abcdef");
    let acquired =
        acquire_with(&harness.request(Some("http://127.0.0.1:1".into()))).expect("outage binding");
    assert!(acquired.bundle.deployment.token == other.deployment.token);
}

#[test]
fn managed_refresh_envelope_auth() {
    let harness = Harness::new();
    let mut managed = fixture_grant(PrincipalKind::AgentRun);
    managed.expires_at = NOW - 1;
    managed = managed.with_checksum();
    let managed_path = harness.home.join("run.json");
    write_grant_file(&managed_path, &managed).unwrap();

    let mut request = harness.request(Some("http://127.0.0.1:9".into()));
    request.managed_bootstrap = Some(managed_path.clone());
    let error = acquire_with(&request)
        .err()
        .unwrap_or_else(|| panic!("no envelope"));
    assert_eq!(error, GrantError::ManagedCapabilityMissing);

    request.managed_envelope = Some(" \n".into());
    let error = acquire_with(&request)
        .err()
        .unwrap_or_else(|| panic!("blank envelope"));
    assert_eq!(error, GrantError::ManagedCapabilityMissing);

    let expired = envelope_token(NOW - 10, PROJECT);
    request.managed_envelope = Some(expired.clone());
    let error = acquire_with(&request)
        .err()
        .unwrap_or_else(|| panic!("expired envelope"));
    assert_eq!(error, GrantError::Expired);

    let mismatch = envelope_token(NOW + 60, "other-project");
    request.managed_envelope = Some(mismatch.clone());
    let error = acquire_with(&request)
        .err()
        .unwrap_or_else(|| panic!("mismatch"));
    assert!(matches!(error, GrantError::Malformed(_)));
}

#[test]
fn config_revision_coherence() {
    let harness = Harness::new();
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.deployment.token = deployment_token(&harness.home);
    grant.config_revision = 2;
    grant = grant.with_checksum();
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(grant.clone()),
        },
        Step::Config { revision: 3 },
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(grant.clone()),
        },
        Step::Config { revision: 2 },
    ]);
    let acquired = acquire_with(&harness.request(Some(scripted.url.clone()))).expect("coherent");
    assert_eq!(acquired.bundle.config_revision, 2);
    assert_eq!(
        acquired
            .settings
            .as_ref()
            .map(|settings| settings.config_revision),
        Some(2)
    );
    let _ = join(scripted);
}

#[test]
fn config_revision_second_mismatch_terminal() {
    let harness = Harness::new();
    let mut prior = fixture_grant(PrincipalKind::Interactive);
    prior.deployment.token = deployment_token(&harness.home);
    prior.config_revision = 1;
    prior.issued_at = NOW - 200;
    prior.expires_at = NOW - 1;
    prior = prior.with_checksum();
    write_cache(
        &harness,
        &prior,
        Some(&CachedSettings {
            config_revision: 1,
            settings: Default::default(),
        }),
    );
    let mut next = prior.clone();
    next.config_revision = 2;
    next = next.with_checksum();
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(next.clone()),
        },
        Step::Config { revision: 3 },
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(next),
        },
        Step::Config { revision: 4 },
    ]);
    write_binding_for(&harness, &scripted.url, &prior.deployment.token);
    let error = acquire_with(&harness.request(Some(scripted.url.clone())))
        .err()
        .unwrap_or_else(|| panic!("second mismatch"));
    assert_eq!(error, GrantError::ConfigRevisionMismatch);
    let _ = join(scripted);
    let cached = load_grant_file(&interactive_cache_path(
        &harness.home,
        &prior.deployment.token,
        PROJECT,
        None,
    ))
    .expect("prior preserved");
    assert_eq!(cached.config_revision, 1);
}

#[test]
fn machine_config_is_grant_presented_and_not_capability() {
    // The operator's session-less grant is the only interactive grant the machine key presents.
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.principal.session_id = None;
    let scripted = spawn_scripted(vec![Step::Config {
        revision: grant.config_revision,
    }]);
    let settings = fetch_runtime_config(&scripted.url, &grant, Some(TOKEN), Duration::from_secs(1))
        .expect("config");
    let requests = join(scripted);
    assert!(requests[0].contains("GET /api/runtime/config"));
    assert!(has_header(&requests[0], GRANT_HEADER));
    assert!(!settings.settings.contains_key("databases.postgres.dsn"));
    assert_eq!(settings.config_revision, grant.config_revision);
}

#[test]
fn managed_runtime_config_fetch_sends_identity_headers() {
    let grant = fixture_grant(PrincipalKind::AgentRun);
    let token = envelope_token(NOW + 60, PROJECT);
    let claims = parse_capability_token(&token).expect("claims");
    let scripted = spawn_scripted(vec![Step::Config {
        revision: grant.config_revision,
    }]);
    fetch_runtime_config(&scripted.url, &grant, Some(&token), Duration::from_secs(1))
        .expect("config");
    let requests = join(scripted);
    assert!(requests[0].contains("GET /api/runtime/config"));
    assert!(has_header(&requests[0], GRANT_HEADER));
    assert_eq!(
        header_value(&requests[0], CALLER_PROJECT_HEADER).as_deref(),
        Some(PROJECT)
    );
    assert_eq!(
        header_value(&requests[0], SESSION_HEADER).as_deref(),
        Some(claims.session_id.as_str())
    );
    assert_eq!(
        header_value(&requests[0], AGENT_RUN_HEADER).as_deref(),
        claims.agent_run_id.as_deref()
    );
    assert!(!has_header(&requests[0], MANAGED_EXECUTION_HEADER));
}

#[test]
fn operator_runtime_config_fetch_sends_no_identity_headers() {
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.principal.session_id = None;
    let scripted = spawn_scripted(vec![Step::Config {
        revision: grant.config_revision,
    }]);
    fetch_runtime_config(&scripted.url, &grant, Some(TOKEN), Duration::from_secs(1))
        .expect("config");
    let requests = join(scripted);
    assert!(!has_header(&requests[0], CALLER_PROJECT_HEADER));
    assert!(!has_header(&requests[0], SESSION_HEADER));
    assert!(!has_header(&requests[0], AGENT_RUN_HEADER));
    assert!(!has_header(&requests[0], MANAGED_EXECUTION_HEADER));
}

fn spawn_managed_challenge(token: &str, grant: GrantBundle) -> Scripted {
    spawn_managed_challenge_with_settings(token, grant, json!({}), 1)
}

fn spawn_managed_challenge_with_settings(
    token: &str,
    grant: GrantBundle,
    settings: Value,
    config_reads: usize,
) -> Scripted {
    let claims = parse_capability_token(token).expect("claims");
    let secret = claims.signature.clone();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = thread::spawn(move || {
        let mut captured = Vec::new();
        for step in 0..2 + config_reads {
            let (mut stream, request) = loop {
                let Ok((mut stream, _)) = listener.accept() else {
                    return captured;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let request = read_http(&mut stream);
                if request.contains("HTTP/") {
                    break (stream, request);
                }
            };
            captured.push(request.clone());
            if step == 0 && request.starts_with("GET /api/runtime/config ") {
                let body = json!({"code": "wrong_schema", "error": "wrong_schema",
                    "message": "grant schema identity does not match"})
                .to_string();
                write!(stream, "HTTP/1.1 403 Forbidden\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).expect("schema rejection");
                return captured;
            }
            let (status, body) = if step == 0 {
                let nonce = request
                    .split("\"nonce\":\"")
                    .nth(1)
                    .and_then(|rest| rest.split('"').next())
                    .unwrap_or_default();
                let proof = hmac_hex(&secret, &b64url_decode(nonce));
                (200, json!({"proof": proof}).to_string())
            } else if step == 1 {
                (
                    200,
                    json!({
                        "grant": serde_json::to_value(&grant).unwrap(),
                        "deployment_token": grant.deployment.token,
                        "fencing_epoch": grant.deployment.fencing_epoch
                    })
                    .to_string(),
                )
            } else {
                (
                    200,
                    json!({
                        "config_revision": grant.config_revision,
                        "settings": settings
                    })
                    .to_string(),
                )
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
        captured
    });
    Scripted { url, requests }
}

#[test]
fn managed_refresh_preserves_daemon_launch_grant_and_interactive_cache() {
    let harness = Harness::new();
    let interactive = fixture_grant(PrincipalKind::Interactive);
    write_binding_for(
        &harness,
        "http://127.0.0.1:1",
        &interactive.deployment.token,
    );
    write_cache(&harness, &interactive, None);
    let cache_path =
        interactive_cache_path(&harness.home, &interactive.deployment.token, PROJECT, None);
    let cache_before = fs::read(&cache_path).unwrap();

    let mut managed = fixture_grant(PrincipalKind::AgentRun);
    managed.expires_at = NOW - 1;
    managed = managed.with_checksum();
    let managed_path = harness.home.join("run.json");
    write_grant_file(&managed_path, &managed).unwrap();
    let mut renewed = managed.clone();
    renewed.expires_at = NOW + 3_000;
    if let PostgresCapability::Direct {
        credential_generation,
        ..
    } = &mut renewed.capabilities.postgres
    {
        *credential_generation += 1;
    }
    renewed = renewed.with_checksum();
    let token = envelope_token(NOW + 60, PROJECT);
    let scripted = spawn_managed_challenge(&token, renewed.clone());
    let mut request = harness.request(Some(scripted.url.clone()));
    request.managed_bootstrap = Some(managed_path.clone());
    request.managed_envelope = Some(token.clone());
    let acquired = acquire_with(&request).expect("refresh");
    let requests = join(scripted);
    assert!(
        requests
            .iter()
            .any(|request| has_header(request, AUTHORIZATION_HEADER)
                && request.contains(&format!("Bearer {token}")))
    );
    assert!(
        !requests
            .iter()
            .any(|request| request.contains(&format!("Bearer {TOKEN}")))
    );
    assert_eq!(acquired.source, GrantSource::ManagedFile);
    assert!(fs::read(&cache_path).unwrap() == cache_before);
    assert_eq!(
        acquired.bundle.credential_generation(),
        renewed.credential_generation()
    );
    assert!(load_grant_file(&managed_path).unwrap() == managed);
}

#[test]
fn managed_renewal_never_writes_or_locks_daemon_assets() {
    for mode in ["expired", "proactive", "presentation"] {
        let harness = Harness::new();
        let mut managed = fixture_grant(PrincipalKind::AgentRun);
        managed.expires_at = match mode {
            "expired" => NOW - 1,
            "proactive" => NOW + 50,
            _ => NOW + 3_500,
        };
        managed = managed.with_checksum();
        let managed_path = harness.home.join("run.json");
        write_grant_file(&managed_path, &managed).unwrap();
        let before = fs::read(&managed_path).unwrap();
        // An unusable lock path makes any client lock attempt fail or time out.
        // Renewal must leave both this sentinel and the launch grant untouched.
        let lock_path = grant_lock_path(&managed_path);
        fs::create_dir(&lock_path).unwrap();
        let mut renewed = fixture_grant(PrincipalKind::AgentRun);
        if let PostgresCapability::Direct {
            credential_generation,
            ..
        } = &mut renewed.capabilities.postgres
        {
            *credential_generation += 1;
        }
        renewed = renewed.with_checksum();
        let token = envelope_token(NOW + 60, PROJECT);
        let scripted = spawn_managed_challenge(&token, renewed.clone());
        let mut request = harness.request(Some(scripted.url.clone()));
        request.managed_bootstrap = Some(managed_path.clone());
        request.managed_envelope = Some(token);
        let acquired = if mode == "presentation" {
            rehandshake(&request)
        } else {
            acquire_with(&request)
        }
        .expect("renew without client writes to daemon assets");
        assert_eq!(join(scripted).len(), 3);
        assert!(acquired.bundle == renewed);
        assert_eq!(
            acquired
                .settings
                .expect("renewed runtime settings")
                .config_revision,
            renewed.config_revision
        );
        assert!(fs::read(&managed_path).unwrap() == before);
        assert!(lock_path.is_dir());
    }
}

#[test]
fn stale_managed_schema_refreshes_with_capability_and_preserves_interactive_cache() {
    let harness = Harness::new();
    let interactive = fixture_grant(PrincipalKind::Interactive);
    write_binding_for(
        &harness,
        "http://127.0.0.1:1",
        &interactive.deployment.token,
    );
    write_cache(&harness, &interactive, None);
    let cache_path =
        interactive_cache_path(&harness.home, &interactive.deployment.token, PROJECT, None);
    let cache_before = fs::read(&cache_path).unwrap();

    let fresh = fixture_grant(PrincipalKind::AgentRun);
    let mut stale = fresh.clone();
    stale.schema_identity.latest_version -= 1;
    stale = stale.with_checksum();
    let managed_path = harness.home.join("run.json");
    write_grant_file(&managed_path, &stale).unwrap();
    let token = envelope_token(NOW + 60, PROJECT);
    let scripted = spawn_managed_challenge(&token, fresh.clone());
    let mut request = harness.request(Some(scripted.url.clone()));
    request.managed_bootstrap = Some(managed_path.clone());
    request.managed_envelope = Some(token.clone());
    request.expected_execution_id = Some("exec-1".into());

    let acquired = acquire_with(&request).expect("refresh stale managed schema");
    let requests = join(scripted);
    assert_eq!(acquired.source, GrantSource::ManagedFile);
    assert_eq!(acquired.bundle.schema_identity, expected_schema_identity());
    assert_eq!(acquired.bundle.principal, fresh.principal);
    assert_eq!(
        load_grant_file(&managed_path).unwrap().schema_identity,
        stale.schema_identity
    );
    assert!(fs::read(&cache_path).unwrap() == cache_before);
    assert!(requests.iter().any(|request| {
        has_header(request, AUTHORIZATION_HEADER) && request.contains(&format!("Bearer {token}"))
    }));
    assert!(
        !requests
            .iter()
            .any(|request| request.contains(&format!("Bearer {TOKEN}")))
    );

    // Only the daemon publishes the refreshed launch grant for offline reuse.
    write_grant_file(&managed_path, &fresh).unwrap();
    request.daemon_url = Some("http://127.0.0.1:1".into());
    let offline = acquire_with(&request).expect("reuse refreshed managed cache offline");
    assert_eq!(offline.bundle.schema_identity, expected_schema_identity());
    assert_eq!(offline.bundle.principal, fresh.principal);
}

#[test]
#[cfg(feature = "ai")]
fn managed_effective_config_fetches_settings_for_fresh_grant_only() {
    let harness = Harness::new();
    let now = unix_now();
    let mut grant = fixture_grant(PrincipalKind::AgentRun);
    grant.issued_at = now - 100;
    grant.expires_at = now + 3500;
    grant = grant.with_checksum();
    let path = harness.home.join("run.json");
    write_grant_file(&path, &grant).expect("private launch grant without settings");
    let _env = PoisonedEnv::apply(&path);
    // SAFETY: PoisonedEnv holds TEST_ENV_LOCK and restores all changed variables.
    unsafe {
        std::env::set_var("GOBBY_AGENT_RUN_ID", "exec-1");
        std::env::remove_var("GOBBY_MANAGED_EXECUTION_ID");
        std::env::remove_var(crate::local_token::AGENT_API_TOKEN_ENV);
        std::env::set_var("GOBBY_SESSION_ID", "cli");
        std::env::set_var("GOBBY_PROJECT_ID", PROJECT);
    }
    let scripted = spawn_scripted(vec![Step::Config {
        revision: grant.config_revision,
    }]);
    let mut layers =
        crate::ai::effective_config::daemon_mode_layers_at(&scripted.url, &harness.home)
            .expect("fresh grant fetches settings from reachable daemon");
    let requests = join(scripted);
    assert_eq!(layers.revision(), grant.config_revision);
    assert_eq!(
        crate::config::ConfigSource::config_value(&mut layers, "ai.embeddings.model"),
        Some("nomic".into())
    );
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with(&format!("GET {RUNTIME_CONFIG_PATH} HTTP/1.1")));
    let header = encode_grant_header(&grant).expect("grant header");
    assert!(header_value(&requests[0], GRANT_HEADER).as_deref() == Some(header.as_str()));
}

#[test]
#[cfg(feature = "ai")]
fn managed_effective_config_refreshes_stale_schema() {
    let harness = Harness::new();
    let now = unix_now();
    let mut fresh = fixture_grant(PrincipalKind::AgentRun);
    fresh.issued_at = now - 100;
    fresh.expires_at = now + 3500;
    fresh = fresh.with_checksum();
    let mut stale = fresh.clone();
    stale.schema_identity.latest_version -= 1;
    stale = stale.with_checksum();
    let path = harness.home.join("run.json");
    write_grant_file(&path, &stale).expect("private launch grant");
    let token = envelope_token(now + 60, PROJECT);
    let mut envelope = serde_json::to_value(&stale).expect("launch envelope");
    envelope["managed_api_token"] = json!(token);
    let bytes = serde_json::to_vec(&envelope).expect("envelope bytes");
    fs::write(&path, &bytes).expect("daemon-published envelope");
    let _env = PoisonedEnv::apply(&path);
    // SAFETY: PoisonedEnv holds TEST_ENV_LOCK and restores all changed variables.
    unsafe {
        std::env::set_var("GOBBY_AGENT_RUN_ID", "exec-1");
        std::env::remove_var("GOBBY_MANAGED_EXECUTION_ID");
        std::env::remove_var(crate::local_token::AGENT_API_TOKEN_ENV);
        std::env::set_var("GOBBY_SESSION_ID", "cli");
        std::env::set_var("GOBBY_PROJECT_ID", PROJECT);
    }
    let scripted = spawn_managed_challenge_with_settings(
        &token,
        fresh.clone(),
        json!({"ai.embeddings.model": "nomic"}),
        1,
    );
    let result = crate::ai::effective_config::daemon_mode_layers_at(&scripted.url, &harness.home);
    let mut layers = result.expect("managed effective config refreshes stale schema");
    let requests = join(scripted);
    assert_eq!(layers.revision(), fresh.config_revision);
    assert_eq!(
        crate::config::ConfigSource::config_value(&mut layers, "ai.embeddings.model"),
        Some("nomic".into())
    );
    assert!(fs::read(path).expect("launch envelope remains daemon-owned") == bytes);
    assert_eq!(requests.len(), 3);
    let refreshed_header = encode_grant_header(&fresh).expect("refreshed grant header");
    assert!(requests[2..].iter().all(|request| {
        header_value(request, GRANT_HEADER).as_deref() == Some(refreshed_header.as_str())
    }));
    assert!(
        requests
            .iter()
            .all(|request| !request.contains(&format!("Bearer {TOKEN}")))
    );
    assert!(
        requests[1..]
            .iter()
            .all(|request| request.contains(&format!("Bearer {token}")))
    );
}

#[test]
#[cfg(feature = "ai")]
fn managed_effective_config_stale_schema_with_unreachable_daemon() {
    let harness = Harness::new();
    let now = unix_now();
    let mut stale = fixture_grant(PrincipalKind::AgentRun);
    stale.issued_at = now - 100;
    stale.expires_at = now + 3500;
    stale.schema_identity.latest_version -= 1;
    stale = stale.with_checksum();
    let path = harness.home.join("run.json");
    write_grant_file(&path, &stale).expect("private launch grant");
    let mut envelope = serde_json::to_value(&stale).expect("launch envelope");
    envelope["managed_api_token"] = json!(envelope_token(now + 60, PROJECT));
    let bytes = serde_json::to_vec(&envelope).expect("envelope bytes");
    fs::write(&path, &bytes).expect("daemon-published envelope");
    let _env = PoisonedEnv::apply(&path);
    // SAFETY: PoisonedEnv holds TEST_ENV_LOCK and restores all changed variables.
    unsafe {
        std::env::set_var("GOBBY_AGENT_RUN_ID", "exec-1");
        std::env::remove_var("GOBBY_MANAGED_EXECUTION_ID");
        std::env::remove_var(crate::local_token::AGENT_API_TOKEN_ENV);
        std::env::set_var("GOBBY_SESSION_ID", "cli");
        std::env::set_var("GOBBY_PROJECT_ID", PROJECT);
    }
    let listener = TcpListener::bind("127.0.0.1:0").expect("isolated endpoint");
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let error = crate::ai::effective_config::daemon_mode_layers_at(&url, &harness.home)
        .err()
        .unwrap_or_else(|| panic!("stale grant needs an available daemon"));
    assert!(matches!(
        error,
        crate::ai::effective_config::EffectiveConfigError::Transport {
            kind: crate::ai::effective_config::EffectiveConfigTransportKind::Unreachable
        }
    ));
    assert!(fs::read(path).expect("launch envelope remains daemon-owned") == bytes);
}

#[test]
#[cfg(feature = "ai")]
fn managed_effective_config_keeps_identity_failure_local_when_daemon_is_unreachable() {
    let harness = Harness::new();
    let mut grant = fixture_grant(PrincipalKind::AgentRun);
    let now = unix_now();
    grant.issued_at = now - 100;
    grant.expires_at = now + 3500;
    grant = grant.with_checksum();
    let path = harness.home.join("run.json");
    write_grant_file(&path, &grant).expect("private launch grant");
    let _env = PoisonedEnv::apply(&path);
    // SAFETY: PoisonedEnv holds TEST_ENV_LOCK and restores all changed variables.
    unsafe {
        std::env::set_var("GOBBY_AGENT_RUN_ID", "wrong-execution");
        std::env::remove_var("GOBBY_MANAGED_EXECUTION_ID");
    }
    let error =
        crate::ai::effective_config::daemon_mode_layers_at("http://127.0.0.1:1", &harness.home)
            .err()
            .unwrap_or_else(|| panic!("wrong managed identity stays a configuration failure"));
    assert!(matches!(
        error,
        crate::ai::effective_config::EffectiveConfigError::LocalConfiguration { .. }
    ));
}

#[test]
fn managed_refresh_rejects_returned_capability_principal_mismatch() {
    for config_retry in [false, true] {
        for field in [
            "session",
            "execution",
            "kind",
            "project",
            "machine",
            "schema",
            "deployment",
            "api",
            "checksum",
        ] {
            let harness = Harness::new();
            let mut existing = fixture_grant(PrincipalKind::AgentRun);
            existing.expires_at = NOW - 1;
            existing = existing.with_checksum();
            let managed_path = harness.home.join("run.json");
            write_grant_file(&managed_path, &existing).unwrap();
            let before = fs::read(&managed_path).unwrap();
            let mut fresh = fixture_grant(PrincipalKind::AgentRun);
            match field {
                "session" => fresh.principal.session_id = Some("another-session".into()),
                "execution" => fresh.principal.execution_id = Some("another-run".into()),
                "kind" => fresh.principal.kind = PrincipalKind::ToolChat,
                "project" => fresh.principal.project_id = "another-project".into(),
                "machine" => fresh.principal.machine_id = "another-machine".into(),
                "schema" => fresh.schema_identity.latest_version -= 1,
                "deployment" => fresh.deployment.token = "another-deployment".into(),
                "api" => fresh.api_contract += 1,
                "checksum" => {}
                _ => unreachable!(),
            }
            fresh = fresh.with_checksum();
            if field == "checksum" {
                fresh.config_revision += 1;
            }
            let mut steps = if config_retry {
                vec![
                    Step::Challenge {
                        valid: true,
                        token: "sig-bytes-for-tests-32!!!!!!!!!!!".into(),
                    },
                    Step::Handshake {
                        grant: Box::new(fixture_grant(PrincipalKind::AgentRun)),
                    },
                    Step::Config { revision: 8 },
                ]
            } else {
                Vec::new()
            };
            steps.extend([
                Step::Challenge {
                    valid: true,
                    token: "sig-bytes-for-tests-32!!!!!!!!!!!".into(),
                },
                Step::Handshake {
                    grant: Box::new(fresh),
                },
            ]);
            let scripted = spawn_scripted(steps);
            let mut request = harness.request(Some(scripted.url.clone()));
            request.managed_bootstrap = Some(managed_path.clone());
            request.managed_envelope = Some(envelope_token(NOW + 60, PROJECT));
            request.expected_execution_id = Some("exec-1".into());
            let result = acquire_with(&request);
            let requests = join(scripted);
            assert!(result.is_err(), "accepted {field}");
            assert!(
                !matches!(
                    result,
                    Err(GrantError::DaemonRequired | GrantError::Timeout)
                ),
                "invalid {field} reached config request (retry={config_retry})"
            );
            assert_eq!(requests.len(), if config_retry { 5 } else { 2 });
            assert!(fs::read(&managed_path).unwrap() == before);
        }
    }
}

#[test]
fn stale_managed_schema_does_not_refresh_invalid_cached_identity() {
    for field in ["project", "machine", "kind", "execution", "api", "checksum"] {
        let harness = Harness::new();
        let mut stale = fixture_grant(PrincipalKind::AgentRun);
        stale.schema_identity.latest_version -= 1;
        match field {
            "project" => stale.principal.project_id = "another-project".into(),
            "machine" => stale.principal.machine_id = "another-machine".into(),
            "kind" => stale.principal.kind = PrincipalKind::Interactive,
            "execution" => stale.principal.execution_id = Some("another-run".into()),
            "api" => stale.api_contract += 1,
            "checksum" => {}
            _ => unreachable!(),
        }
        stale = stale.with_checksum();
        if field == "checksum" {
            stale.config_revision += 1;
        }
        let managed_path = harness.home.join("run.json");
        fs::write(&managed_path, serde_json::to_vec(&stale).unwrap()).unwrap();
        let before = fs::read(&managed_path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut request =
            harness.request(Some(format!("http://{}", listener.local_addr().unwrap())));
        request.managed_bootstrap = Some(managed_path.clone());
        request.managed_envelope = Some(envelope_token(NOW + 60, PROJECT));
        request.expected_execution_id = Some("exec-1".into());
        let result = acquire_with(&request);
        assert!(result.is_err(), "accepted invalid cached {field}");
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "network access for {field}"
        );
        assert!(fs::read(&managed_path).unwrap() == before);
    }
}

#[test]
fn stale_managed_schema_fails_closed_without_usable_capability_or_daemon() {
    for case in [
        "absent",
        "expired",
        "wrong-project",
        "wrong-session",
        "malformed",
        "offline",
    ] {
        let harness = Harness::new();
        let mut stale = fixture_grant(PrincipalKind::AgentRun);
        stale.schema_identity.latest_version -= 1;
        if case == "wrong-session" {
            stale.principal.session_id = Some("another-session".into());
        }
        stale = stale.with_checksum();
        let managed_path = harness.home.join("run.json");
        write_grant_file(&managed_path, &stale).unwrap();
        let before = fs::read(&managed_path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = if case == "offline" {
            "http://127.0.0.1:1".into()
        } else {
            format!("http://{}", listener.local_addr().unwrap())
        };
        let mut request = harness.request(Some(url));
        request.managed_bootstrap = Some(managed_path.clone());
        request.managed_envelope = match case {
            "absent" => None,
            "expired" => Some(envelope_token(NOW - 1, PROJECT)),
            "wrong-project" => Some(envelope_token(NOW + 60, "another-project")),
            "malformed" => Some("invalid-envelope".into()),
            _ => Some(envelope_token(NOW + 60, PROJECT)),
        };
        request.expected_execution_id = Some("exec-1".into());
        let error = acquire_with(&request)
            .err()
            .unwrap_or_else(|| panic!("{case}"));
        assert!(
            matches!(
                error,
                GrantError::Expired
                    | GrantError::ManagedCapabilityMissing
                    | GrantError::Malformed(_)
                    | GrantError::SchemaMismatch { .. }
            ),
            "unexpected {case}"
        );
        assert!(fs::read(&managed_path).unwrap() == before);
    }
}

#[test]
fn stale_managed_schema_preserves_cache_when_challenge_authentication_fails() {
    let harness = Harness::new();
    let mut stale = fixture_grant(PrincipalKind::AgentRun);
    stale.schema_identity.latest_version -= 1;
    stale = stale.with_checksum();
    let managed_path = harness.home.join("run.json");
    write_grant_file(&managed_path, &stale).unwrap();
    let before = fs::read(&managed_path).unwrap();
    let scripted = spawn_scripted(vec![Step::Challenge {
        valid: false,
        token: String::new(),
    }]);
    let mut request = harness.request(Some(scripted.url.clone()));
    request.managed_bootstrap = Some(managed_path.clone());
    request.managed_envelope = Some(envelope_token(NOW + 60, PROJECT));
    let result = acquire_with(&request);
    assert_eq!(join(scripted).len(), 1);
    assert!(result.is_err());
    assert!(fs::read(&managed_path).unwrap() == before);
}

#[test]
fn stale_managed_schema_rejects_downgrade_without_returning_stale_cache() {
    let harness = Harness::new();
    let mut stale = fixture_grant(PrincipalKind::AgentRun);
    stale.schema_identity.latest_version -= 1;
    let mut fresh = fixture_grant(PrincipalKind::AgentRun);
    for (grant, generation) in [(&mut stale, 5), (&mut fresh, 4)] {
        let PostgresCapability::Direct {
            credential_generation,
            ..
        } = &mut grant.capabilities.postgres
        else {
            panic!("fixture must contain direct credentials");
        };
        *credential_generation = generation;
        *grant = grant.clone().with_checksum();
    }
    let managed_path = harness.home.join("run.json");
    write_grant_file(&managed_path, &stale).unwrap();
    let before = fs::read(&managed_path).unwrap();
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: "sig-bytes-for-tests-32!!!!!!!!!!!".into(),
        },
        Step::Handshake {
            grant: Box::new(fresh),
        },
    ]);
    let mut request = harness.request(Some(scripted.url.clone()));
    request.managed_bootstrap = Some(managed_path.clone());
    request.managed_envelope = Some(envelope_token(NOW + 60, PROJECT));
    let result = acquire_with(&request);
    assert_eq!(join(scripted).len(), 2);
    assert!(matches!(result, Err(GrantError::SchemaMismatch { .. })));
    assert!(fs::read(&managed_path).unwrap() == before);
}

#[test]
fn stale_maintenance_schema_refreshes_without_a_session_principal() {
    let harness = Harness::new();
    let mut fresh = fixture_grant(PrincipalKind::Maintenance);
    fresh.principal.session_id = None;
    fresh = fresh.with_checksum();
    let mut stale = fresh.clone();
    stale.schema_identity.latest_version -= 1;
    stale = stale.with_checksum();
    let managed_path = harness.home.join("maintenance.json");
    write_grant_file(&managed_path, &stale).unwrap();
    let payload = json!({
        "exp": NOW + 60, "iat": NOW, "machine_id": MACHINE,
        "project_id": PROJECT, "session_id": "exec-1",
        "managed_execution_id": "exec-1", "kind": "maintenance",
    });
    let encoded = openssl::base64::encode_block(payload.to_string().as_bytes())
        .replace('+', "-")
        .replace('/', "_")
        .trim_end_matches('=')
        .to_string();
    let token = format!(
        "gobby-agent-v1.{encoded}.{}",
        envelope_token(NOW + 60, PROJECT)
            .rsplit('.')
            .next()
            .unwrap()
    );
    let scripted = spawn_managed_challenge(&token, fresh.clone());
    let mut request = harness.request(Some(scripted.url.clone()));
    request.managed_bootstrap = Some(managed_path.clone());
    request.managed_envelope = Some(token);
    request.expected_execution_id = Some("exec-1".into());
    // Rejection leaves the fixture's requests unconsumed; assert before joining.
    let acquired = acquire_with(&request).expect("refresh sessionless maintenance grant");
    assert_eq!(join(scripted).len(), 3);
    assert_eq!(acquired.bundle.principal, fresh.principal);
    assert_eq!(
        load_grant_file(&managed_path).unwrap().schema_identity,
        stale.schema_identity
    );
}

#[test]
fn managed_config_retry_rejects_generation_downgrade_before_config_request() {
    let harness = Harness::new();
    let mut existing = fixture_grant(PrincipalKind::AgentRun);
    existing.expires_at = NOW - 1;
    let mut initial = fixture_grant(PrincipalKind::AgentRun);
    let mut retried = initial.clone();
    for (grant, generation) in [(&mut existing, 4), (&mut initial, 6), (&mut retried, 5)] {
        let PostgresCapability::Direct {
            credential_generation,
            ..
        } = &mut grant.capabilities.postgres
        else {
            panic!("fixture must contain direct credentials");
        };
        *credential_generation = generation;
        *grant = grant.clone().with_checksum();
    }
    let managed_path = harness.home.join("run.json");
    write_grant_file(&managed_path, &existing).unwrap();
    let before = fs::read(&managed_path).unwrap();
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: "sig-bytes-for-tests-32!!!!!!!!!!!".into(),
        },
        Step::Handshake {
            grant: Box::new(initial),
        },
        Step::Config { revision: 8 },
        Step::Challenge {
            valid: true,
            token: "sig-bytes-for-tests-32!!!!!!!!!!!".into(),
        },
        Step::Handshake {
            grant: Box::new(retried),
        },
    ]);
    let mut request = harness.request(Some(scripted.url.clone()));
    request.managed_bootstrap = Some(managed_path.clone());
    request.managed_envelope = Some(envelope_token(NOW + 60, PROJECT));
    request.expected_execution_id = Some("exec-1".into());
    let result = acquire_with(&request);
    assert_eq!(join(scripted).len(), 5);
    assert!(
        matches!(result, Err(GrantError::Malformed(ref message)) if message.contains("generation downgrade")),
        "unexpected renewal result"
    );
    assert!(fs::read(&managed_path).unwrap() == before);
}

#[test]
fn managed_renewal_revalidates_concurrent_cache_replacement() {
    for field in [
        "schema",
        "project",
        "machine",
        "session",
        "execution",
        "deployment",
    ] {
        let harness = Harness::new();
        let mut existing = fixture_grant(PrincipalKind::AgentRun);
        existing.expires_at = NOW - 1;
        existing = existing.with_checksum();
        let mut replaced = fixture_grant(PrincipalKind::AgentRun);
        match field {
            "schema" => replaced.schema_identity.latest_version -= 1,
            "project" => replaced.principal.project_id = "another-project".into(),
            "machine" => replaced.principal.machine_id = "another-machine".into(),
            "session" => replaced.principal.session_id = Some("another-session".into()),
            "execution" => replaced.principal.execution_id = Some("another-run".into()),
            "deployment" => replaced.deployment.token = "another-deployment".into(),
            _ => unreachable!(),
        }
        replaced = replaced.with_checksum();
        let managed_path = harness.home.join("run.json");
        write_grant_file(&managed_path, &replaced).unwrap();
        let before = fs::read(&managed_path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut request =
            harness.request(Some(format!("http://{}", listener.local_addr().unwrap())));
        request.managed_bootstrap = Some(managed_path.clone());
        request.managed_envelope = Some(envelope_token(NOW + 60, PROJECT));
        request.expected_execution_id = Some("exec-1".into());
        let ctx = super::AcquireCtx::from_request(&request).unwrap();
        let result = super::refresh_or_fail(
            &ctx,
            Some(&existing),
            GrantSource::ManagedFile,
            managed_path.clone(),
            true,
            true,
            None,
        );
        assert!(result.is_err(), "accepted replaced {field}");
        assert!(fs::read(&managed_path).unwrap() == before);
    }
}

#[test]
fn managed_refresh_uses_envelope_not_operator_on_wire() {
    let harness = Harness::new();
    let mut managed = fixture_grant(PrincipalKind::AgentRun);
    managed.expires_at = NOW - 1;
    managed = managed.with_checksum();
    let managed_path = harness.home.join("run.json");
    write_grant_file(&managed_path, &managed).unwrap();
    let mut renewed = managed.clone();
    renewed.expires_at = NOW + 3_000;
    renewed = renewed.with_checksum();
    let token = envelope_token(NOW + 60, PROJECT);
    let scripted = spawn_managed_challenge(&token, renewed);
    let mut request = harness.request(Some(scripted.url.clone()));
    request.managed_bootstrap = Some(managed_path.clone());
    request.managed_envelope = Some(token.clone());
    acquire_with(&request).expect("refresh");
    let requests = join(scripted);
    let handshake = requests
        .iter()
        .find(|request| request.contains("POST /api/runtime/handshake HTTP"))
        .expect("handshake");
    assert!(handshake.contains(&format!("Bearer {token}")));
    assert!(!handshake.contains(&format!("Bearer {TOKEN}")));
}

#[test]
fn managed_handshake_sends_identity_headers_matching_claims() {
    let harness = Harness::new();
    let mut managed = fixture_grant(PrincipalKind::AgentRun);
    managed.expires_at = NOW - 1;
    managed = managed.with_checksum();
    let managed_path = harness.home.join("run.json");
    write_grant_file(&managed_path, &managed).unwrap();
    let mut renewed = managed.clone();
    renewed.expires_at = NOW + 3_000;
    renewed = renewed.with_checksum();
    let token = envelope_token(NOW + 60, PROJECT);
    let claims = parse_capability_token(&token).expect("claims");
    let scripted = spawn_managed_challenge(&token, renewed);
    let mut request = harness.request(Some(scripted.url.clone()));
    request.managed_bootstrap = Some(managed_path);
    request.managed_envelope = Some(token.clone());
    acquire_with(&request).expect("refresh");
    let requests = join(scripted);

    // The daemon's capability matrix binds identity on the handshake route:
    // the caller-project, session, and owner headers must match the claims.
    let handshake = requests
        .iter()
        .find(|request| request.contains("POST /api/runtime/handshake HTTP"))
        .expect("handshake");
    assert_eq!(
        header_value(handshake, CALLER_PROJECT_HEADER).as_deref(),
        Some(claims.project_id.as_str())
    );
    assert_eq!(
        header_value(handshake, SESSION_HEADER).as_deref(),
        Some(claims.session_id.as_str())
    );
    assert_eq!(
        header_value(handshake, AGENT_RUN_HEADER),
        claims.agent_run_id
    );
    assert!(!has_header(handshake, MANAGED_EXECUTION_HEADER));

    // The challenge is a public pre-credential route and carries none of them.
    let challenge = requests
        .iter()
        .find(|request| request.contains("POST /api/runtime/handshake/challenge HTTP"))
        .expect("challenge");
    assert!(!has_header(challenge, CALLER_PROJECT_HEADER));
    assert!(!has_header(challenge, SESSION_HEADER));
    assert!(!has_header(challenge, AGENT_RUN_HEADER));
}

#[test]
#[serial_test::serial]
fn stale_epoch_single_retry() {
    let harness = Harness::new();
    let mut cached = fixture_grant(PrincipalKind::Interactive);
    cached.deployment.token = deployment_token(&harness.home);
    cached.deployment.fencing_epoch = 1;
    cached = cached.with_checksum();

    let mut fresh = cached.clone();
    fresh.deployment.fencing_epoch = 2;
    fresh = fresh.with_checksum();
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(fresh.clone()),
        },
        Step::Config {
            revision: fresh.config_revision,
        },
    ]);
    write_binding_for(&harness, &scripted.url, &cached.deployment.token);
    write_cache(&harness, &cached, None);
    let mut request = harness.request(Some(scripted.url.clone()));
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let result = present_with_single_retry(&request, |grant| {
        let n = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == 0 {
            assert_eq!(grant.deployment.fencing_epoch, 1);
            Err(GrantError::Malformed("stale_epoch".to_string()))
        } else {
            assert_eq!(grant.deployment.fencing_epoch, 2);
            Ok(grant.deployment.fencing_epoch)
        }
    });
    assert_eq!(result.expect("retry"), 2);
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    let requests = join(scripted);
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.contains("POST /api/runtime/handshake HTTP"))
            .count(),
        1
    );

    let exhausted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(fresh.clone()),
        },
        Step::Config {
            revision: fresh.config_revision,
        },
    ]);
    request.daemon_url = Some(exhausted.url.clone());
    write_binding_for(&harness, &exhausted.url, &cached.deployment.token);
    write_cache(&harness, &cached, None);
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let error = present_with_single_retry(&request, |_grant| -> Result<(), GrantError> {
        attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(GrantError::Malformed("stale_epoch".to_string()))
    })
    .err()
    .unwrap_or_else(|| panic!("exhausted"));
    assert!(error.is_stale_epoch() || matches!(error, GrantError::Malformed(_)));
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    let requests = join(exhausted);
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.contains("POST /api/runtime/handshake HTTP"))
            .count(),
        1
    );
}

#[test]
fn write_coherent_pair_is_single_envelope() {
    let harness = Harness::new();
    let grant = fixture_grant(PrincipalKind::Interactive);
    let settings = CachedSettings {
        config_revision: grant.config_revision,
        settings: Default::default(),
    };
    let path = interactive_cache_path(&harness.home, &grant.deployment.token, PROJECT, None);
    write_coherent_pair(&path, &grant, &settings).expect("envelope");
    assert!(!settings_cache_path(&path).exists());
    let loaded = load_grant_file(&path).expect("unwrap grant");
    assert_eq!(loaded.config_revision, grant.config_revision);
    match super::cache::inspect_cache_pair(&path).expect("pair") {
        Some(super::cache::CachePair::Coherent(loaded_grant, loaded_settings)) => {
            assert_eq!(loaded_grant.config_revision, grant.config_revision);
            assert_eq!(loaded_settings.config_revision, grant.config_revision);
        }
        _ => panic!("expected coherent envelope"),
    }
}

#[test]
fn write_coherent_pair_rejects_revision_mismatch() {
    let harness = Harness::new();
    let grant = fixture_grant(PrincipalKind::Interactive);
    let settings = CachedSettings {
        config_revision: grant.config_revision + 1,
        settings: Default::default(),
    };
    let path = interactive_cache_path(&harness.home, &grant.deployment.token, PROJECT, None);
    let error = write_coherent_pair(&path, &grant, &settings)
        .err()
        .unwrap_or_else(|| panic!("mismatch"));
    assert_eq!(error, GrantError::ConfigRevisionMismatch);
    assert!(!path.exists());
}

#[test]
fn torn_two_file_cache_is_not_served_offline() {
    let harness = Harness::new();
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.config_revision = 2;
    grant = grant.with_checksum();
    write_binding_for(&harness, "http://127.0.0.1:1", &grant.deployment.token);
    write_torn_two_file_cache(
        &harness,
        &grant,
        &CachedSettings {
            config_revision: 1,
            settings: [("ai.embeddings.model".into(), "stale".into())]
                .into_iter()
                .collect(),
        },
    );
    let acquired =
        acquire_with(&harness.request(Some("http://127.0.0.1:1".into()))).expect("grant only");
    assert_eq!(acquired.bundle.config_revision, 2);
    assert_eq!(acquired.settings, None);
}

#[test]
fn torn_two_file_cache_rehandshakes_when_reachable() {
    let harness = Harness::new();
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.deployment.token = deployment_token(&harness.home);
    grant.config_revision = 2;
    grant = grant.with_checksum();
    write_torn_two_file_cache(
        &harness,
        &grant,
        &CachedSettings {
            config_revision: 1,
            settings: Default::default(),
        },
    );
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(grant.clone()),
        },
        Step::Config { revision: 2 },
    ]);
    write_binding_for(&harness, &scripted.url, &grant.deployment.token);
    let acquired = acquire_with(&harness.request(Some(scripted.url.clone()))).expect("rehandshake");
    let _ = join(scripted);
    assert_eq!(acquired.source, GrantSource::Handshake);
    assert_eq!(
        acquired
            .settings
            .as_ref()
            .map(|settings| settings.config_revision),
        Some(2)
    );
    let path = interactive_cache_path(&harness.home, &grant.deployment.token, PROJECT, None);
    assert!(!settings_cache_path(&path).exists());
    match super::cache::inspect_cache_pair(&path).expect("pair") {
        Some(super::cache::CachePair::Coherent(loaded_grant, loaded_settings)) => {
            assert_eq!(loaded_grant.config_revision, 2);
            assert_eq!(loaded_settings.config_revision, 2);
        }
        _ => panic!("expected coherent envelope"),
    }
}

#[test]
fn handshake_persist_does_not_leave_settings_sibling() {
    let harness = Harness::new();
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.deployment.token = deployment_token(&harness.home);
    grant = grant.with_checksum();
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(grant.clone()),
        },
        Step::Config {
            revision: grant.config_revision,
        },
    ]);
    let acquired = acquire_with(&harness.request(Some(scripted.url.clone()))).expect("handshake");
    let _ = join(scripted);
    assert_eq!(acquired.source, GrantSource::Handshake);
    let path = interactive_cache_path(&harness.home, &grant.deployment.token, PROJECT, None);
    assert!(!settings_cache_path(&path).exists());
    assert!(matches!(
        super::cache::inspect_cache_pair(&path).expect("pair"),
        Some(super::cache::CachePair::Coherent(_, _))
    ));
}

#[test]
fn maintenance_principal_is_managed_and_serializes() {
    assert!(PrincipalKind::Maintenance.is_managed());
    let grant = fixture_grant(PrincipalKind::Maintenance);
    assert_eq!(grant.principal.kind, PrincipalKind::Maintenance);
    assert_eq!(grant.principal.execution_id.as_deref(), Some("exec-1"));
    let value = serde_json::to_value(&grant.principal).expect("serialize");
    assert_eq!(value["kind"], "maintenance");
    let claims = CapabilityClaims {
        session_id: "exec-1".into(),
        project_id: PROJECT.into(),
        machine_id: MACHINE.into(),
        iat: NOW,
        exp: NOW + 60,
        agent_run_id: None,
        managed_execution_id: Some("exec-1".into()),
        kind: Some(PrincipalKind::Maintenance),
        signature: vec![0; 32],
    };
    assert!(claims.matches_principal(&grant.principal));
    let tool_claims = CapabilityClaims {
        session_id: "exec-1".into(),
        project_id: PROJECT.into(),
        machine_id: MACHINE.into(),
        iat: NOW,
        exp: NOW + 60,
        agent_run_id: None,
        managed_execution_id: Some("exec-1".into()),
        kind: Some(PrincipalKind::ToolChat),
        signature: vec![0; 32],
    };
    assert!(!tool_claims.matches_principal(&grant.principal));
}

fn grant_json_without_api_contract(grant: &GrantBundle) -> Vec<u8> {
    let mut value = serde_json::to_value(grant).expect("json");
    value
        .as_object_mut()
        .expect("object")
        .remove("api_contract");
    serde_json::to_vec(&value).expect("serialize")
}

fn grant_json_with_unknown_field(grant: &GrantBundle) -> Vec<u8> {
    let mut value = serde_json::to_value(grant).expect("json");
    value
        .as_object_mut()
        .expect("object")
        .insert("credential_generation".into(), json!(1));
    serde_json::to_vec(&value).expect("serialize")
}

#[test]
fn managed_grant_file_parse_failure_names_source() {
    let harness = Harness::new();
    let grant = fixture_grant(PrincipalKind::AgentRun);
    let path = harness.home.join("managed.json");
    fs::write(&path, grant_json_without_api_contract(&grant)).expect("write");
    let mut request = harness.request(Some("http://127.0.0.1:1".into()));
    request.managed_bootstrap = Some(path.clone());
    let error = acquire_with(&request)
        .err()
        .unwrap_or_else(|| panic!("managed parse"));
    let source = format!("managed grant file {}", path.display());
    assert_eq!(
        error,
        GrantError::ApiContractMismatch {
            grant_contract: None,
            binary_contract: EXPECTED_API_CONTRACT,
            source: Some(source.clone()),
        }
    );
    assert!(
        error.to_string().starts_with(&format!("{source}:")),
        "display must name the managed file"
    );
}

fn cache_rehandshake_fixture(harness: &Harness) -> (GrantBundle, PathBuf) {
    let mut grant = fixture_grant(PrincipalKind::Interactive);
    grant.deployment.token = deployment_token(&harness.home);
    grant.config_revision = 2;
    grant = grant.with_checksum();
    let path = interactive_cache_path(&harness.home, &grant.deployment.token, PROJECT, None);
    fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    (grant, path)
}

fn assert_cache_rehandshakes(harness: &Harness, grant: &GrantBundle, path: &Path) {
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(grant.clone()),
        },
        Step::Config { revision: 2 },
    ]);
    write_binding_for(harness, &scripted.url, &grant.deployment.token);
    let acquired = acquire_with(&harness.request(Some(scripted.url.clone()))).expect("rehandshake");
    let _ = join(scripted);
    assert_eq!(acquired.source, GrantSource::Handshake);
    match super::cache::inspect_cache_pair(path).expect("rewritten cache must parse") {
        Some(_) => {}
        None => panic!("handshake must rewrite a valid cache"),
    }
}

#[test]
fn a_cached_grant_with_an_unknown_field_is_replaced_by_a_fresh_handshake() {
    let harness = Harness::new();
    let (grant, path) = cache_rehandshake_fixture(&harness);
    fs::write(&path, grant_json_with_unknown_field(&grant)).expect("write");
    assert_cache_rehandshakes(&harness, &grant, &path);
}

#[test]
fn a_cached_grant_from_another_api_contract_is_replaced_by_a_fresh_handshake() {
    let harness = Harness::new();
    let (grant, path) = cache_rehandshake_fixture(&harness);
    fs::write(&path, grant_json_without_api_contract(&grant)).expect("write");
    assert_cache_rehandshakes(&harness, &grant, &path);
}

#[test]
fn a_skewed_handshake_after_a_discarded_cache_fails_loudly_without_a_second_try() {
    let harness = Harness::new();
    let (grant, path) = cache_rehandshake_fixture(&harness);
    fs::write(&path, grant_json_with_unknown_field(&grant)).expect("write");
    let skewed: Value =
        serde_json::from_slice(&grant_json_with_unknown_field(&grant)).expect("skewed");
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Reject {
            status: 200,
            body: json!({
                "grant": skewed,
                "deployment_token": grant.deployment.token,
                "fencing_epoch": grant.deployment.fencing_epoch,
            })
            .to_string(),
        },
    ]);
    write_binding_for(&harness, &scripted.url, &grant.deployment.token);
    let error = acquire_with(&harness.request(Some(scripted.url.clone())))
        .err()
        .unwrap_or_else(|| panic!("a skewed handshake must fail"));
    match error {
        GrantError::PayloadSkew { detail } => assert!(
            detail.starts_with("daemon handshake response:") && detail.contains("unknown field"),
            "the handshake skew must name its source and serde cause: {detail}"
        ),
        other => panic!("expected PayloadSkew from the handshake, got {other:?}"),
    }
    let requests = join(scripted);
    assert_eq!(requests.len(), 2, "exactly one challenge and one handshake");
    assert!(!path.exists(), "the skewed cache must stay discarded");
}

#[test]
fn a_skewed_cached_grant_offline_is_discarded_and_needs_the_daemon() {
    let harness = Harness::new();
    let (grant, path) = cache_rehandshake_fixture(&harness);
    fs::write(&path, grant_json_with_unknown_field(&grant)).expect("write");
    write_binding_for(&harness, "http://127.0.0.1:1", &grant.deployment.token);
    let error = acquire_with(&harness.request(Some("http://127.0.0.1:1".into())))
        .err()
        .unwrap_or_else(|| panic!("offline acquisition must fail"));
    assert_eq!(error, GrantError::DaemonRequired);
    assert!(!path.exists(), "the skewed cache must be discarded");
}

#[test]
fn a_rehandshake_over_a_skewed_cached_grant_handshakes_and_rewrites_it() {
    let harness = Harness::new();
    let (grant, path) = cache_rehandshake_fixture(&harness);
    fs::write(&path, grant_json_with_unknown_field(&grant)).expect("write");
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(grant.clone()),
        },
        Step::Config { revision: 2 },
    ]);
    write_binding_for(&harness, &scripted.url, &grant.deployment.token);
    let acquired = rehandshake(&harness.request(Some(scripted.url.clone()))).expect("rehandshake");
    let _ = join(scripted);
    assert_eq!(acquired.source, GrantSource::Handshake);
    assert!(
        super::cache::inspect_cache_pair(&path)
            .expect("rewritten cache must parse")
            .is_some(),
        "the handshake must rewrite the skewed cache"
    );
}

#[test]
fn a_valid_higher_generation_cache_from_a_concurrent_acquire_is_kept() {
    let harness = Harness::new();
    let (grant, path) = cache_rehandshake_fixture(&harness);
    let mut newer = grant.clone();
    newer.capabilities.postgres = PostgresCapability::Unavailable {};
    newer.deployment.fencing_epoch = grant.deployment.fencing_epoch + 10;
    let newer = newer.with_checksum();
    write_grant_file(&path, &newer).expect("write");
    let ctx = super::AcquireCtx::from_request(&harness.request(None)).expect("ctx");
    let acquired = super::persist_interactive(&ctx, grant, TOKEN).expect("keep");
    assert_eq!(acquired.source, GrantSource::Cache);
    assert_eq!(acquired.bundle, newer);
    assert_eq!(load_grant_file(&path).expect("cache"), newer);
}

#[test]
fn a_shared_cache_from_another_deployment_is_not_served() {
    let harness = Harness::new();
    let (grant, path) = cache_rehandshake_fixture(&harness);
    let mut foreign = grant.clone();
    foreign.deployment.token = "another-deployment".into();
    write_grant_file(&path, &foreign.with_checksum()).expect("write");
    let ctx = super::AcquireCtx::from_request(&harness.request(None)).expect("ctx");
    let shared = super::fresh_shared_grant(&ctx, &path, &grant.deployment.token).expect("read");
    assert!(
        shared.is_none(),
        "a cache at this deployment's path must carry this deployment's token"
    );
}

fn config_retry_with(harness: &Harness, retried: GrantBundle) -> (GrantError, PathBuf) {
    let (grant, path) = cache_rehandshake_fixture(harness);
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(grant.clone()),
        },
        Step::Config { revision: 3 },
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(retried),
        },
    ]);
    write_binding_for(harness, &scripted.url, &grant.deployment.token);
    let error = acquire_with(&harness.request(Some(scripted.url.clone())))
        .err()
        .unwrap_or_else(|| panic!("an unvalidated retried grant must be refused"));
    let _ = join(scripted);
    (error, path)
}

#[test]
fn a_config_retry_grant_for_another_project_is_refused_and_not_cached() {
    let harness = Harness::new();
    let (mut retried, _) = cache_rehandshake_fixture(&harness);
    retried.principal.project_id = "another-project".into();
    let (error, path) = config_retry_with(&harness, retried.with_checksum());
    assert_eq!(
        error,
        GrantError::Malformed("grant project does not match local project".into())
    );
    assert!(!path.exists(), "a refused grant must not be cached");
}

#[test]
fn a_config_retry_grant_from_another_deployment_is_refused_and_not_cached() {
    let harness = Harness::new();
    let (mut retried, _) = cache_rehandshake_fixture(&harness);
    retried.deployment.token = "another-deployment".into();
    let (error, path) = config_retry_with(&harness, retried.with_checksum());
    assert_eq!(error, GrantError::DeploymentMismatch);
    assert!(!path.exists(), "a refused grant must not be cached");
}

#[test]
fn handshake_parse_failure_names_source() {
    let grant = fixture_grant(PrincipalKind::Interactive);
    let body = json!({
        "grant": serde_json::from_slice::<Value>(&grant_json_without_api_contract(&grant))
            .expect("value")
    })
    .to_string();
    let error = super::handshake::grant_from_handshake(super::handshake::HttpResponse {
        status: 200,
        body,
    })
    .err()
    .unwrap_or_else(|| panic!("handshake parse"));
    assert_eq!(
        error,
        GrantError::ApiContractMismatch {
            grant_contract: None,
            binary_contract: EXPECTED_API_CONTRACT,
            source: Some("daemon handshake response".into()),
        }
    );
}

#[test]
fn refresh_or_fail_reread_names_cached_grant_source() {
    let harness = Harness::new();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let existing = fixture_grant(PrincipalKind::Interactive);
    let dest = harness.home.join("stale-cache.json");
    fs::write(&dest, grant_json_with_unknown_field(&existing)).expect("write");
    let ctx = super::AcquireCtx::from_request(&harness.request(Some(url))).expect("ctx");
    let error = super::refresh_or_fail(
        &ctx,
        Some(&existing),
        GrantSource::Cache,
        dest.clone(),
        false,
        true,
        None,
    )
    .err()
    .unwrap_or_else(|| panic!("reread parse"));
    drop(listener);
    let source = format!("cached grant {}", dest.display());
    match error {
        GrantError::PayloadSkew { detail } => {
            assert!(
                detail.starts_with(&format!("{source}:")),
                "detail must name the cached grant"
            );
        }
        _ => panic!("expected PayloadSkew"),
    }
}

/// A refresh rereads a cache file that now holds a checksummed grant for
/// another project. With a higher generation than the daemon's reply, the
/// handshake would not overwrite it, so the reply must still win.
fn assert_refresh_never_serves_a_foreign_cache(higher_generation: bool) {
    let harness = Harness::new();
    let (grant, path) = cache_rehandshake_fixture(&harness);
    let mut foreign = grant.clone();
    foreign.principal.project_id = "another-project".into();
    if higher_generation {
        foreign.capabilities.postgres = PostgresCapability::Unavailable {};
        foreign.deployment.fencing_epoch = grant.deployment.fencing_epoch + 10;
    }
    write_grant_file(&path, &foreign.with_checksum()).expect("write");
    let scripted = spawn_scripted(vec![
        Step::Challenge {
            valid: true,
            token: TOKEN.into(),
        },
        Step::Handshake {
            grant: Box::new(grant.clone()),
        },
        Step::Config { revision: 2 },
    ]);
    write_binding_for(&harness, &scripted.url, &grant.deployment.token);
    let ctx =
        super::AcquireCtx::from_request(&harness.request(Some(scripted.url.clone()))).expect("ctx");
    let acquired = super::refresh_or_fail(
        &ctx,
        Some(&grant),
        GrantSource::Cache,
        path.clone(),
        false,
        true,
        None,
    )
    .expect("refresh");
    assert_eq!(acquired.bundle.principal.project_id, PROJECT);
    assert_eq!(acquired.source, GrantSource::Handshake);
    let _ = join(scripted);
    let cached = load_grant_file(&path).expect("the handshake grant is cached");
    assert_eq!(cached.principal.project_id, PROJECT);
}

#[test]
fn a_replaced_interactive_cache_for_another_project_is_not_served_by_a_refresh() {
    assert_refresh_never_serves_a_foreign_cache(false);
}

#[test]
fn a_foreign_cache_with_a_higher_generation_is_not_served_by_a_refresh() {
    assert_refresh_never_serves_a_foreign_cache(true);
}

#[test]
fn envelope_cache_with_skewed_grant_reports_inner_typed_error() {
    let harness = Harness::new();
    let grant = fixture_grant(PrincipalKind::Interactive);
    let inner =
        serde_json::from_slice::<Value>(&grant_json_with_unknown_field(&grant)).expect("inner");
    let envelope = json!({
        "grant": inner,
        "settings": {
            "config_revision": grant.config_revision,
            "settings": {}
        }
    });
    let path = harness.home.join("envelope.json");
    fs::write(&path, serde_json::to_vec(&envelope).expect("serialize")).expect("write");
    let error = load_grant_file(&path)
        .err()
        .unwrap_or_else(|| panic!("envelope skew"));
    match error {
        GrantError::PayloadSkew { detail } => {
            assert!(
                detail.contains("unknown field") && detail.contains("credential_generation"),
                "must report the inner grant's unknown field"
            );
            assert!(
                !detail.contains("unknown field `grant`")
                    && !detail.contains("unknown field `settings`"),
                "must not reparse the envelope as a bare grant"
            );
        }
        _ => panic!("expected inner PayloadSkew"),
    }
}

#[test]
fn inspect_cached_grant_reports_malformed_reason() {
    let harness = Harness::new();
    let grant = fixture_grant(PrincipalKind::Interactive);
    write_binding_for(&harness, "http://127.0.0.1:60887", &grant.deployment.token);
    let path = interactive_cache_path(&harness.home, &grant.deployment.token, PROJECT, None);
    fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    fs::write(&path, grant_json_with_unknown_field(&grant)).expect("write");
    let inspected = inspect_cached_grant_at(
        &harness.project_root,
        Some(&harness.home),
        Some("http://127.0.0.1:60887"),
        Some(NOW),
    );
    match inspected {
        CachedGrantInspection::Malformed { reason } => {
            assert!(!reason.is_empty(), "malformed inspection must explain why");
            assert!(
                reason.contains("payload skew") || reason.contains("unknown field"),
                "reason must surface the parse failure"
            );
        }
        _ => panic!("expected Malformed {{ reason }}"),
    }
}

#[test]
fn inspect_cached_grant_missing_file_is_absent() {
    let harness = Harness::new();
    let grant = fixture_grant(PrincipalKind::Interactive);
    write_binding_for(&harness, "http://127.0.0.1:60887", &grant.deployment.token);
    let inspected = inspect_cached_grant_at(
        &harness.project_root,
        Some(&harness.home),
        Some("http://127.0.0.1:60887"),
        Some(NOW),
    );
    assert!(matches!(inspected, CachedGrantInspection::Absent));
}

#[test]
fn annotate_source_preserves_io_context() {
    let error = super::inspection::annotate_source(
        GrantError::Io("Operation not permitted (os error 1)".to_string()),
        "managed grant file /tmp/grant.json",
    );

    assert_eq!(
        error,
        GrantError::Io(
            "managed grant file /tmp/grant.json: Operation not permitted (os error 1)".to_string()
        )
    );
}

#[test]
fn load_grant_file_io_error_names_path() {
    let path = Path::new("\0");
    let error = super::cache::load_grant_file(path)
        .err()
        .unwrap_or_else(|| panic!("invalid path must fail"));
    let GrantError::Io(message) = error else {
        panic!("invalid path must produce an IO error");
    };

    assert!(
        message.starts_with(&format!("grant file {}:", path.display())),
        "IO error must name its grant file, got {message}"
    );
}

#[test]
fn grant_lock_io_error_names_path() {
    let path = Path::new("\0");
    let Err(GrantError::Io(message)) = super::cache::try_lock(path) else {
        panic!("invalid lock path must produce an IO error");
    };

    assert!(
        message.starts_with(&format!("grant lock {}:", path.display())),
        "IO error must name its grant lock, got {message}"
    );
}

// Changing this inventory requires bumping EXPECTED_API_CONTRACT (Rust) and
// API_CONTRACT (Python) together and regenerating the goldens.
const GRANT_FIELD_INVENTORY: &[&str] = &[
    "api_contract",
    "capabilities",
    "config_revision",
    "deployment",
    "expires_at",
    "issued_at",
    "payload_checksum",
    "postgres.credential_generation",
    "postgres.dsn",
    "postgres.mode",
    "postgres.role_name",
    "postgres.valid_until",
    "principal",
    "schema_identity",
    "signature",
    "version",
];

fn serialized_field_inventory(value: &Value) -> Vec<String> {
    let mut names: Vec<String> = value.as_object().expect("object").keys().cloned().collect();
    let postgres = value
        .pointer("/capabilities/postgres")
        .and_then(Value::as_object)
        .expect("postgres");
    names.extend(postgres.keys().map(|key| format!("postgres.{key}")));
    names.sort();
    names
}

#[test]
fn payload_skew_unknown_field_golden_is_payload_skew() {
    let raw = fs::read(golden_dir().join("payload_skew_unknown_field.json"))
        .expect("payload_skew_unknown_field.json");
    let value: Value = serde_json::from_slice(raw.trim_ascii()).expect("json");
    assert_eq!(value["api_contract"], EXPECTED_API_CONTRACT);
    assert_eq!(value["future_capability_probe"], 1);
    let error = parse_grant_json(&raw)
        .err()
        .unwrap_or_else(|| panic!("skew"));
    assert!(
        matches!(error, GrantError::PayloadSkew { .. }),
        "expected PayloadSkew"
    );
    assert_eq!(error.cli_code(), "payload_skew");
}

#[test]
fn grant_field_inventory_matches_expected_api_contract() {
    let (_, grant) = load_golden("direct_datastores.json");
    assert_eq!(grant.api_contract, EXPECTED_API_CONTRACT);
    let value = serde_json::to_value(&grant).expect("json");
    let actual = serialized_field_inventory(&value);
    assert_eq!(actual, GRANT_FIELD_INVENTORY);
}

/// The lease, the grant and Python must agree on one deployment token, so the grant's derivation
/// is Python's (`gobby_core::deployment::deployment_token`): a missing home is normalized
/// lexically and a link loop keeps the looping path. The golden is Python's, recorded in
/// `crate::deployment::tests`.
#[cfg(unix)]
#[test]
fn grant_deployment_token_is_the_python_faithful_derivation() {
    assert_eq!(
        deployment_token(Path::new("/nonexistent-gobby-golden/a/../b")),
        "1bf17e883d885502",
        "a missing home normalizes `..` as Python's resolve does"
    );
    let dir = tempfile::tempdir().expect("temporary root");
    let root = dir.path().canonicalize().expect("canonical root");
    std::os::unix::fs::symlink("loop2", root.join("loop1")).expect("loop1");
    std::os::unix::fs::symlink("loop1", root.join("loop2")).expect("loop2");
    let looping = root.join("loop1").join("x");
    assert_eq!(
        deployment_token(&looping),
        crate::deployment::deployment_token(&looping)
    );
}

/// Answers one request. Sends the listener's name and how many credential and identity
/// headers it was sent before answering, and never the header values.
fn answer_once(
    name: &'static str,
    status: &'static str,
    headers: String,
    sender: std::sync::mpsc::Sender<(&'static str, usize)>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a listener");
    let url = format!("http://{}/", listener.local_addr().expect("local addr"));
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept a request");
        let request = read_http(&mut stream);
        let sent = [
            AUTHORIZATION_HEADER,
            GRANT_HEADER,
            MACHINE_HEADER,
            CALLER_PROJECT_HEADER,
            SESSION_HEADER,
        ]
        .iter()
        .filter(|header| has_header(&request, header))
        .count();
        sender.send((name, sent)).expect("record the request");
        write!(
            stream,
            "HTTP/1.1 {status}\r\n{headers}content-length: 0\r\nconnection: close\r\n\r\n"
        )
        .expect("answer the request");
    });
    url
}

/// ureq keeps custom headers on a redirect to another origin. It follows a 302 for both
/// methods, but a 307 or 308 only for the GET.
#[test]
fn http_json_does_not_follow_redirects() {
    let grant = fixture_grant(PrincipalKind::Interactive);
    let outcomes = [("GET", None), ("POST", Some("{}".to_string()))].map(|(method, body)| {
        let (sender, requests) = std::sync::mpsc::channel();
        let target = answer_once("target", "200 OK", String::new(), sender.clone());
        let daemon = answer_once(
            "daemon",
            "302 Found",
            format!("location: {target}\r\n"),
            sender,
        );
        let status = super::handshake::http_json(
            method,
            &daemon,
            body,
            Some("synthetic-token"),
            Some(&grant),
            &[
                (MACHINE_HEADER, MACHINE),
                (CALLER_PROJECT_HEADER, PROJECT),
                (SESSION_HEADER, "session-test"),
            ],
            Duration::from_secs(2),
        )
        .map(|response| response.status)
        .ok();
        (method, status, requests.try_iter().collect::<Vec<_>>())
    });

    assert_eq!(
        outcomes,
        [
            ("GET", Some(302), vec![("daemon", 5)]),
            ("POST", Some(302), vec![("daemon", 5)]),
        ],
        "(method, status returned, credential and identity headers each listener was sent)"
    );
}
