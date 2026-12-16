use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::llm::status::{
    OpenAiAudioStatus, VoiceAudioStatus, WhisperAudioStatus, WhisperAvailability, llm_status,
};
use gobby_ai::providers::version_gate::{peek, publish};
use gobby_ai::registry::{AdapterStyle, Capability, CapabilityRegistry};
use gobby_ai::{AiState, LocalStore};
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use serde_json::{Value, json};
use tokio::sync::watch;

const LOOPBACK: &str = "http://127.0.0.1:9";

pub(super) fn state(values: Value, host: Arc<dyn AiHost>) -> Arc<AiState> {
    state_with_store(values, host, None)
}

pub(super) fn state_with_store(
    values: Value,
    host: Arc<dyn AiHost>,
    store: Option<LocalStore>,
) -> Arc<AiState> {
    let snapshot = AiConfigSnapshot::from_active(
        ActiveState {
            revision: 41,
            document: serde_json::from_value(json!({
                "desired_values": {},
                "active_values": values,
                "desired_overrides": {},
                "pending_restart_keys": [],
                "failed_live_keys": {},
                "desired_bindings": {},
                "active_bindings": {},
            }))
            .expect("active state document"),
        },
        "ai-registry-fixture",
    )
    .expect("valid synthetic registry config");
    let (_, config) = watch::channel(Some(Arc::new(snapshot)));
    AiState::with_serve_pool(config, Arc::new(NoSecrets), host, store)
}

fn registry(values: Value) -> CapabilityRegistry {
    CapabilityRegistry::build(&state(values, Arc::new(FixtureHost::default())))
}

struct NoSecrets;

impl SecretSource for NoSecrets {
    fn open_sealed<'a>(
        &'a self,
        _token: &'a str,
        _aad: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("the registry fixture has no sealed values");
    }

    fn secret<'a>(&'a self, _name: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("the registry fixture has no secret references");
    }
}

#[derive(Default)]
struct Probe {
    executable: Option<PathBuf>,
    output: String,
    calls: usize,
}

#[derive(Default)]
pub(super) struct FixtureHost {
    probe: Mutex<Probe>,
}

impl FixtureHost {
    fn select(&self, executable: PathBuf, output: &str) {
        let mut probe = self.probe.lock().unwrap();
        probe.executable = Some(executable);
        probe.output = output.into();
    }

    fn calls(&self) -> usize {
        self.probe.lock().unwrap().calls
    }
}

impl AiHost for FixtureHost {
    fn send(&self, _request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        panic!("registry status reads existing evidence without provider traffic");
    }

    fn run(
        &self,
        argv: &[&str],
        timeout: Duration,
    ) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        let mut probe = self.probe.lock().unwrap();
        let executable = probe.executable.as_ref().expect("selected fake executable");
        let executable = executable.canonicalize().expect("resolve fake executable");
        assert_eq!(argv, [executable.to_str().unwrap(), "--version"]);
        assert_eq!(timeout, Duration::from_secs(10));
        probe.calls += 1;
        let stdout = probe.output.clone();
        Box::pin(async move {
            tokio::task::yield_now().await;
            Ok(CommandOutput {
                code: Some(0),
                stdout,
                stderr: String::new(),
            })
        })
    }

    fn which(&self, name: &str) -> Option<PathBuf> {
        if name == "agy" {
            return self.probe.lock().unwrap().executable.clone();
        }
        None
    }

    fn jitter(&self, low: f64, _high: f64) -> f64 {
        low
    }
}

struct ExecutableFixture(PathBuf);

impl ExecutableFixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("gobby-ai-agy-fixture-{}", std::process::id()));
        fs::create_dir(&root).expect("unique AGY fixture directory");
        Self(root)
    }

    fn replace(&self, bytes: &[u8]) -> PathBuf {
        let path = self.0.join("agy");
        fs::write(&path, bytes).expect("fake AGY executable identity");
        path
    }
}

impl Drop for ExecutableFixture {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("agy"));
        let _ = fs::remove_dir(&self.0);
    }
}

#[tokio::test]
async fn agy_probe_is_once_per_executable_identity() {
    let host = Arc::new(FixtureHost::default());
    let state = state(json!({}), Arc::<FixtureHost>::clone(&host));
    let fixture = ExecutableFixture::new();

    assert_eq!(peek(&state).reason, "version probe has not run");
    publish(&state).await;
    let missing = peek(&state);
    assert!(!missing.supported);
    assert_eq!(missing.required_version, "1.1.18");
    assert_eq!(missing.installed_version, None);
    assert_eq!(missing.identity, None);
    assert_eq!(
        missing.reason,
        "Installed Antigravity version none does not meet required version 1.1.18."
    );
    assert_eq!(host.calls(), 0, "an absent executable must not spawn");

    host.select(fixture.replace(b"first"), "Antigravity v1.1.17");
    tokio::join!(publish(&state), publish(&state));
    let stale = peek(&state);
    assert!(!stale.supported);
    assert_eq!(stale.installed_version.as_deref(), Some("1.1.17"));
    assert_eq!(host.calls(), 1);

    host.select(fixture.replace(b"different length"), "not a version");
    let revalidating = peek(&state);
    assert!(!revalidating.supported);
    assert_eq!(
        revalidating.reason,
        "Antigravity binary changed; revalidating"
    );
    assert_eq!(host.calls(), 1, "peek must not spawn");
    tokio::join!(publish(&state), publish(&state));
    let bad = peek(&state);
    assert!(!bad.supported);
    assert_eq!(bad.installed_version, None);
    assert!(bad.reason.contains("unparseable"));
    assert_eq!(host.calls(), 2);

    host.select(fixture.replace(b"final"), "Antigravity v1.1.18");
    tokio::join!(publish(&state), publish(&state));
    let ready = peek(&state);
    assert!(ready.supported);
    assert_eq!(ready.installed_version.as_deref(), Some("1.1.18"));
    assert_ne!(ready.identity, bad.identity);
    assert_eq!(host.calls(), 3);
}

#[test]
fn registry_includes_external_feature_candidate_overrides() {
    let registry = registry(json!({
        "code_index.symbol_summary.candidates": ["codex/fixture-registry-external"],
    }));
    let text = registry.status(Capability::TextGenerate);
    let codex = text
        .bindings
        .iter()
        .find(|binding| binding.provider == "codex")
        .unwrap();
    assert!(
        codex
            .models
            .iter()
            .any(|model| model == "fixture-registry-external")
    );
}

#[test]
fn registry_collects_all_external_feature_candidates_in_python_order() {
    // DaemonConfig field order, including nested feature models.
    let sections = [
        "session_summary",
        "gobby-tasks.expansion",
        "gobby-tasks.validation",
        "recommend_tools",
        "tool_summarizer",
        "import_mcp_server",
        "memory.kg",
        "memory.dream",
        "session_feedback.review",
        "project_verification_synthesis",
        "pipelines.prompt_step",
        "chat",
        "merge_resolution",
        "skill_description",
        "code_index.symbol_summary",
        "code_index.community_label",
    ];
    let mut values = serde_json::Map::new();
    let models: Vec<_> = sections
        .iter()
        .enumerate()
        .map(|(index, section)| {
            let model = format!("fixture-registry-external-{index}");
            values.insert(
                format!("{section}.candidates"),
                json!([format!("codex/{model}")]),
            );
            model
        })
        .collect();
    let registry = registry(Value::Object(values));
    let text = registry.status(Capability::TextGenerate);
    let codex = text
        .bindings
        .iter()
        .find(|binding| binding.provider == "codex")
        .unwrap();
    assert_eq!(codex.models, models);
}

#[test]
fn registry_feature_models_use_generation_profile_defaults_without_duplicates() {
    let registry = registry(json!({
        "ai.generation.profile_defaults.feature_low": ["codex/fixture-profile-low"],
        "ai.generation.profile_defaults.feature_mid": ["codex/fixture-profile-mid"],
        "ai.generation.profile_defaults.feature_high": ["codex/fixture-profile-high"],
        "session_summary.candidates": ["codex/fixture-explicit"],
        "gobby-tasks.expansion.candidates": ["codex/fixture-explicit"],
    }));
    let text = registry.status(Capability::TextGenerate);
    let codex = text
        .bindings
        .iter()
        .find(|binding| binding.provider == "codex")
        .unwrap();
    assert_eq!(
        codex.models,
        [
            "fixture-explicit",
            "fixture-profile-mid",
            "fixture-profile-low",
            "fixture-profile-high"
        ]
    );
}

#[test]
fn registry_feature_profile_override_selects_its_candidates() {
    let registry = registry(json!({
        "session_summary.profile": "feature_high",
        "ai.generation.profile_defaults.feature_low": ["codex/fixture-profile-low"],
        "ai.generation.profile_defaults.feature_mid": ["codex/fixture-profile-mid"],
        "ai.generation.profile_defaults.feature_high": ["codex/fixture-profile-high"],
    }));
    let text = registry.status(Capability::TextGenerate);
    let codex = text
        .bindings
        .iter()
        .find(|binding| binding.provider == "codex")
        .unwrap();
    assert_eq!(
        codex.models,
        [
            "fixture-profile-high",
            "fixture-profile-mid",
            "fixture-profile-low"
        ]
    );
}

#[test]
fn registry_matches_python_builder() {
    let registry = registry(json!({
        "ai.generation.endpoints.alpha.api_base": "https://alpha.example.test/v1",
        "ai.generation.endpoints.alpha.model": "fixture-model",
        "ai.generation.endpoints.alpha.probed_model": "fixture-served-model",
        "ai.generation.endpoints.alpha.input_modalities": ["text", "image"],
        "ai.decisions.api_base": "https://default.example.test",
        "ai.decisions.model": "shared-model",
        "ai.decisions.overrides.choice.api_base": "https://choice.example.test/v1",
        "ai.decisions.overrides.choice.wire_api": "openrouter-decisions",
        "ai.decisions.overrides.choice.model": "shared-model",
        "ai.decisions.overrides.noul.api_base": "https://noul.example.test",
        "ai.decisions.overrides.noul.model": "noul-model",
    }));
    let text = registry.status(Capability::TextGenerate);
    let providers: Vec<_> = text
        .bindings
        .iter()
        .map(|binding| binding.provider.as_str())
        .collect();
    assert_eq!(
        providers,
        ["endpoint:alpha", "claude", "codex", "droid", "grok", "agy"]
    );
    assert_eq!(text.reason(), None);
    let endpoint = &text.bindings[0];
    assert_eq!(endpoint.adapter_style, AdapterStyle::OpenaiCompatible);
    assert_eq!(endpoint.models, ["fixture-model"]);
    assert_eq!(
        endpoint.metadata,
        json!({
            "display_name": "alpha",
            "api_base": "https://alpha.example.test/v1",
            "endpoint": "alpha",
            "execution_provider": "endpoint:alpha",
            "protocol": "openai-compatible",
            "wire_api": "chat-completions",
            "model": "fixture-model",
            "probed_model": "fixture-served-model",
            "input_modalities": ["text", "image"],
        })
        .as_object()
        .unwrap()
        .clone()
    );

    let status = registry.status(Capability::Decide);
    let [binding] = status.bindings.as_slice() else {
        panic!("one decision binding")
    };
    assert_eq!(
        binding.provider, "systemone",
        "a served default names the binding"
    );
    assert_eq!(binding.models, ["shared-model", "noul-model"]);
    assert_eq!(status.reason(), None);
    assert_eq!(
        binding.metadata["routes"],
        json!({
            "choice": {"available": true, "provider": "openrouter", "wire_api": "openrouter-decisions", "model": "shared-model", "max_input_tokens": 8192},
            "noul": {"available": true, "provider": "systemone", "wire_api": "systemone", "model": "noul-model", "max_input_tokens": 8192},
            "score": {"available": true, "provider": "systemone", "wire_api": "systemone", "model": "shared-model", "max_input_tokens": 8192},
            "box": {"available": false, "reason": "box cannot run on wire_api 'systemone'; route box to a backend that can serve it: openrouter-decisions"},
        })
    );
}

#[test]
fn tool_chat_probe_preserves_configured_skip() {
    let registry = registry(json!({
        "ai.generation.endpoints.skipped.api_base": "https://skip.example.test/v1",
        "ai.generation.endpoints.skipped.model": "skipped-model",
        "ai.generation.endpoints.skipped.probed_tools": true,
        "ai.generation.endpoints.failed.api_base": "https://failed.example.test/v1",
        "ai.generation.endpoints.failed.model": "failed-model",
        "ai.generation.endpoints.failed.tool_chat": true,
        "ai.generation.endpoints.failed.probed_tools": false,
        "ai.generation.endpoints.responses.api_base": "https://responses.example.test/v1?token=fixture-query#fixture-fragment",
        "ai.generation.endpoints.responses.model": "responses-model",
        "ai.generation.endpoints.responses.wire_api": "responses",
        "ai.generation.endpoints.responses.tool_chat": true,
    }));
    let status = registry.status(Capability::ToolChat);
    let endpoints: BTreeMap<_, _> = status
        .bindings
        .iter()
        .filter(|binding| binding.provider.starts_with("endpoint:"))
        .map(|binding| (binding.provider.as_str(), binding))
        .collect();
    assert_eq!(
        endpoints.keys().copied().collect::<Vec<_>>(),
        ["endpoint:failed", "endpoint:responses"]
    );
    let failed = endpoints["endpoint:failed"];
    assert!(!failed.available);
    assert_eq!(
        failed.reason.as_deref(),
        Some(
            "Tool-call probe failed for endpoint 'failed'; tool_chat remains configured but unavailable until a successful activation."
        )
    );
    assert_eq!(failed.metadata["supports_tools"], false);

    let responses = endpoints["endpoint:responses"];
    assert!(responses.available);
    assert_eq!(responses.adapter_style, AdapterStyle::Daemon);
    assert_eq!(responses.metadata["wire_api"], "responses");
    assert_eq!(responses.metadata["execution_provider"], "codex");
    assert_eq!(responses.metadata["supports_tools"], true);
    let snapshot = registry.status_snapshot();
    for capability in ["text_generate", "tool_chat"] {
        let bindings = snapshot["capabilities"][capability]["bindings"]
            .as_array()
            .unwrap();
        let binding = bindings
            .iter()
            .find(|binding| binding["provider"] == "endpoint:responses")
            .expect("responses endpoint binding");
        assert_eq!(
            binding["metadata"]["api_base"],
            "https://responses.example.test/v1"
        );
    }
    let serialized = snapshot.to_string();
    for sentinel in ["fixture-query", "fixture-fragment"] {
        assert!(!serialized.contains(sentinel));
    }
}

#[test]
fn decide_is_unavailable_only_when_no_type_is_served() {
    let override_only = registry(json!({
        "ai.decisions.overrides.choice.api_base": "https://choice.example.test/v1",
        "ai.decisions.overrides.choice.wire_api": "openrouter-decisions",
        "ai.decisions.overrides.choice.model": "choice-model",
    }))
    .status(Capability::Decide);
    let [served] = override_only.bindings.as_slice() else {
        panic!("one decision binding")
    };
    assert!(override_only.available());
    assert_eq!(served.provider, "openrouter");
    assert_eq!(served.models, ["choice-model"]);
    assert_eq!(served.metadata["routes"]["choice"]["available"], true);
    assert_eq!(served.metadata["routes"]["score"]["available"], false);

    let absent = registry(json!({})).status(Capability::Decide);
    let [unserved] = absent.bindings.as_slice() else {
        panic!("one unavailable decision binding")
    };
    assert!(!absent.available());
    assert_eq!(unserved.provider, "systemone");
    assert!(unserved.models.is_empty());
    assert_eq!(
        absent.reason().as_deref(),
        Some(
            "Decision capability requires ai.decisions.api_base and model, or an ai.decisions.overrides entry for a type."
        )
    );
}

#[tokio::test]
async fn llm_status_without_audio_matches_python() {
    let manifest: Value =
        serde_json::from_str(include_str!("../../../tests/contracts/v3/manifest.json")).unwrap();
    for source in [
        include_str!("../../../tests/contracts/v3/catalog_ai_status_default_capabilities.json"),
        include_str!("../../../tests/contracts/v3/catalog_ai_status_endpoint_capabilities.json"),
        include_str!("../../../tests/contracts/v3/catalog_ai_status_decision_routes.json"),
    ] {
        let recorded: Value = serde_json::from_str(source).unwrap();
        let group = recorded["group"].as_str().unwrap();
        let mut values = serde_json::Map::new();
        if let Some(config) = manifest["groups"]["catalog_ai"][group]["config"].as_object() {
            for (key, value) in config.iter().filter(|(key, _)| key.starts_with("ai.")) {
                let value = match value
                    .as_str()
                    .and_then(|text| text.strip_prefix("@loopback:"))
                {
                    Some(loopback) => {
                        let (_, suffix) = loopback.split_once('@').expect("loopback token suffix");
                        json!(format!("{LOOPBACK}{suffix}"))
                    }
                    None => value.clone(),
                };
                values.insert(key.clone(), value);
            }
        }
        if group == "llm_wire" {
            // The same low-tier override as catalog_ai_generate_profile_defaults.sql.
            values.insert(
                "ai.generation.profile_defaults.feature_low".into(),
                json!([{"candidate": "endpoint:synthetic-answer/synthetic-answer-model"}]),
            );
        }
        let mut expected = recorded["response"]["body"].clone();
        for (pointer, normalizer) in recorded["normalizers"].as_object().into_iter().flatten() {
            if let Some(pointer) = pointer
                .strip_prefix("/response/body")
                .filter(|pointer| pointer.ends_with("/api_base"))
            {
                let value = expected
                    .pointer_mut(pointer)
                    .expect("recorded URL normalizer target");
                let sample = normalizer["sample"].as_str().unwrap();
                assert_eq!(sample, LOOPBACK);
                *value = json!(value.as_str().unwrap().replace("@pattern@", sample));
            }
        }

        let ai = state(Value::Object(values), Arc::new(FixtureHost::default()));
        // The recorder starts the daemon, which publishes AGY's absent binary before status.
        publish(&ai).await;
        let mut actual = CapabilityRegistry::build(&ai).status_snapshot();
        let actual_caps = actual["capabilities"]
            .as_object_mut()
            .expect("registry snapshot has capabilities");
        let expected_caps = expected["capabilities"].as_object_mut().unwrap();
        for audio in ["audio_transcribe", "audio_translate"] {
            let cap = actual_caps
                .remove(audio)
                .expect("native audio status is present");
            assert_eq!(
                cap,
                json!({
                    "capability": audio,
                    "available": false,
                    "state": "unavailable",
                    "reason": format!("No capability bindings registered for {audio}."),
                    "bindings": [],
                })
            );
            expected_caps
                .remove(audio)
                .expect("Python audio status is present");
        }
        // AGY's model list is no longer bundled (docs/port/record.md, debt:AI-1B).
        let mut agy_bindings = expected_caps
            .get_mut("text_generate")
            .and_then(|capability| capability.get_mut("bindings"))
            .and_then(Value::as_array_mut)
            .expect("recorded text generation bindings")
            .iter_mut()
            .filter(|binding| {
                binding["provider"] == "agy" && binding["capability"] == "text_generate"
            });
        let agy = agy_bindings
            .next()
            .expect("recorded AGY text generation binding");
        assert_eq!(agy["strict_models"], json!(true));
        agy["models"] = json!([]);
        agy["strict_models"] = json!(false);
        assert_eq!(
            agy["metadata"]
                .as_object_mut()
                .expect("recorded AGY binding metadata")
                .remove("model_catalog_source"),
            Some(json!("bundled"))
        );
        assert!(
            agy_bindings.next().is_none(),
            "unique AGY text generation binding"
        );
        assert_eq!(actual, expected, "recorded Python LLM status for {group}");
    }
}

#[test]
fn llm_status_matches_python() {
    let recorded: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_status_default_capabilities.json"
    ))
    .expect("recorded default LLM status");
    let ai = state(json!({}), Arc::new(FixtureHost::default()));
    let voice = VoiceAudioStatus {
        whisper: Some(WhisperAudioStatus {
            model: "base".into(),
            device: "auto".into(),
            compute_type: "int8".into(),
            availability: WhisperAvailability::VoiceDisabled,
        }),
        ..VoiceAudioStatus::default()
    };
    let mut expected = CapabilityRegistry::build(&ai).status_snapshot();
    for capability in ["audio_transcribe", "audio_translate"] {
        expected["capabilities"][capability] =
            recorded["response"]["body"]["capabilities"][capability].clone();
    }
    assert_eq!(llm_status(&ai, &voice), expected);
}

#[test]
fn recorded_audio_status_matches_python() {
    let cases = [
        (
            include_str!("../../../tests/contracts/v3/catalog_ai_status_voice_disabled.json"),
            WhisperAvailability::VoiceDisabled,
            None,
        ),
        (
            include_str!("../../../tests/contracts/v3/catalog_ai_status_stt_disabled.json"),
            WhisperAvailability::SttDisabled,
            None,
        ),
        (
            include_str!("../../../tests/contracts/v3/catalog_ai_status_whisper_availability.json"),
            WhisperAvailability::Available,
            None,
        ),
        (
            include_str!("../../../tests/contracts/v3/catalog_ai_status_openai_audio_config.json"),
            WhisperAvailability::SttDisabled,
            Some(OpenAiAudioStatus {
                provider: "synthetic-audio".into(),
                url: "http://127.0.0.1:9/v1".into(),
                model: "synthetic-audio-model".into(),
                transcription_enabled: true,
                translation_enabled: false,
                timeout_seconds: 3.0,
            }),
        ),
    ];
    let host = Arc::new(FixtureHost::default());
    let ai = state(json!({}), host.clone());
    for (recording, availability, remote) in cases {
        let recorded: Value = serde_json::from_str(recording).expect("recorded LLM status");
        let voice = VoiceAudioStatus {
            whisper: Some(WhisperAudioStatus {
                model: "base".into(),
                device: "auto".into(),
                compute_type: "int8".into(),
                availability,
            }),
            openai_compatible: remote.into_iter().collect(),
        };
        let actual = llm_status(&ai, &voice);
        for capability in ["audio_transcribe", "audio_translate"] {
            assert_eq!(
                actual["capabilities"][capability],
                recorded["response"]["body"]["capabilities"][capability],
                "{}: {capability}",
                recorded["name"],
            );
        }
    }
    assert_eq!(host.calls(), 0);
}

#[test]
fn audio_bindings_use_voice_seam() {
    let host = Arc::new(FixtureHost::default());
    let ai = state(json!({}), host.clone());
    let cases = [
        (None, Some("No daemon voice config supplied."), None),
        (
            Some(WhisperAvailability::SttDisabled),
            Some("voice.stt_enabled is false."),
            None,
        ),
        (
            Some(WhisperAvailability::RuntimeUnavailable),
            Some("faster-whisper is not installed."),
            Some(json!(false)),
        ),
        (
            Some(WhisperAvailability::Available),
            None,
            Some(json!(true)),
        ),
    ];
    for (availability, reason, runtime_available) in cases {
        let voice = VoiceAudioStatus {
            whisper: availability.map(|availability| WhisperAudioStatus {
                model: "tiny".into(),
                device: "cpu".into(),
                compute_type: "int8".into(),
                availability,
            }),
            ..VoiceAudioStatus::default()
        };
        let snapshot = llm_status(&ai, &voice);
        for capability in ["audio_transcribe", "audio_translate"] {
            let status = &snapshot["capabilities"][capability];
            assert_eq!(status["available"], json!(reason.is_none()));
            assert_eq!(status["reason"], json!(reason));
            let bindings = status["bindings"].as_array().expect("audio bindings");
            assert_eq!(bindings.len(), 1);
            let whisper = &bindings[0];
            assert_eq!(whisper["provider"], "whisper");
            assert_eq!(whisper["adapter_style"], "local");
            assert_eq!(whisper["reason"], json!(reason));
            if availability.is_some() {
                assert_eq!(whisper["models"], json!(["tiny"]));
                assert_eq!(whisper["metadata"]["device"], "cpu");
                assert_eq!(whisper["metadata"]["compute_type"], "int8");
            } else {
                assert_eq!(whisper["models"], json!([]));
                assert_eq!(whisper["metadata"], json!({}));
            }
            assert_eq!(
                whisper["metadata"].get("runtime_available"),
                runtime_available.as_ref()
            );
        }
    }
    assert_eq!(host.calls(), 0);
}

#[test]
fn audio_status_preserves_remote_binding_order_flags_and_public_url() {
    let ai = state(json!({}), Arc::new(FixtureHost::default()));
    let endpoint = |provider: &str, model: &str, transcription_enabled, translation_enabled| {
        OpenAiAudioStatus {
            provider: provider.into(),
            url:
                "https://demo:fixture-userinfo@audio.example/v1?tag=fixture-query#fixture-fragment"
                    .into(),
            model: model.into(),
            transcription_enabled,
            translation_enabled,
            timeout_seconds: 30.5,
        }
    };
    let voice = VoiceAudioStatus {
        whisper: None,
        openai_compatible: vec![
            endpoint(" Fixture ", "audio-model", false, true),
            endpoint("fixture", "duplicate", true, false),
            endpoint("whisper", "duplicate-local", true, true),
        ],
    };
    let snapshot = llm_status(&ai, &voice);
    for (capability, enabled) in [("audio_transcribe", false), ("audio_translate", true)] {
        let status = &snapshot["capabilities"][capability];
        assert_eq!(status["available"], json!(enabled));
        let bindings = status["bindings"].as_array().expect("audio bindings");
        assert_eq!(bindings.len(), 2);
        assert_eq!(bindings[0]["provider"], "whisper");
        let reason = (!enabled)
            .then(|| format!("{capability} is disabled for this OpenAI-compatible binding."));
        assert_eq!(
            bindings[1],
            json!({
                "capability": capability,
                "provider": "fixture",
                "adapter_style": "openai_compatible",
                "available": enabled,
                "reason": reason,
                "models": ["audio-model"],
                "strict_models": false,
                "metadata": {"url":"https://audio.example/v1", "timeout_seconds":30.5},
            })
        );
    }
}
