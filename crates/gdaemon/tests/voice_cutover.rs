//! Dormant Voice probe and AI capability projection before the live status route.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
#[cfg(unix)]
use std::{fs, os::unix::fs::PermissionsExt};

use gobby_ai::AiState;
use gobby_ai::config::SecretSource;
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::llm::status::{VoiceAudioStatus, llm_status};
use gobby_core::bootstrap::{RouteBackend, RunMode};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::route_family::BoxFut;
use gobby_daemon::voice_audio::{bind_voice_probe, composed_llm_status};
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use gobby_voice::VoiceSttProbe;
use serde_json::json;
use tokio::sync::watch;

struct NoEffects;

impl AiHost for NoEffects {
    fn send(&self, _request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        panic!("a dormant status read must not send provider traffic");
    }

    fn run(
        &self,
        _argv: &[&str],
        _timeout: Duration,
    ) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("a dormant status read must not run a provider child");
    }

    fn which(&self, _name: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _high: f64) -> f64 {
        low
    }
}

impl SecretSource for NoEffects {
    fn open_sealed<'a>(
        &'a self,
        _token: &'a str,
        _aad: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("a dormant status read must not open secrets");
    }

    fn secret<'a>(&'a self, _name: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("a dormant status read must not fetch secrets");
    }
}

fn ai() -> Arc<AiState> {
    let (_, config) = watch::channel(None);
    AiState::new(config, Arc::new(NoEffects), Arc::new(NoEffects))
}

fn active(voice: bool, stt: bool) -> ActiveState {
    ActiveState {
        revision: 2,
        document: serde_json::from_value(json!({
            "desired_values": {"voice.enabled": !voice, "voice.stt_enabled": !stt},
            "active_values": {
                "voice.enabled": voice,
                "voice.stt_enabled": stt,
                "voice.whisper_model_size": "tiny",
            },
            "desired_overrides": {},
            "pending_restart_keys": [],
            "failed_live_keys": {},
            "desired_bindings": {},
            "active_bindings": {},
        }))
        .unwrap(),
    }
}

fn context(mode: RunMode, backend: RouteBackend, root: &Path) -> FamilyContext {
    let home = root.join("unused-home");
    let mut services = Extensions::new();
    bind_voice_probe(&mut services, mode, backend, &home, &[root.to_owned()]);
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home,
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: services,
    })
}

#[cfg(unix)]
fn place_ffmpeg_sentinel(root: &Path) {
    let file = root.join("ffmpeg");
    fs::write(&file, b"#!/bin/sh\n: > \"${0%/*}/ffmpeg-ran\"\nexit 1\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn conditional_probe_moves_llm_status() {
    let root = tempfile::tempdir().unwrap();
    let ai = ai();
    let enabled = active(true, true);
    let no_voice = llm_status(&ai, &VoiceAudioStatus::default());
    for (mode, backend) in [
        (RunMode::Hub, RouteBackend::Proxy),
        (RunMode::Standalone, RouteBackend::Compare),
        (RunMode::Node, RouteBackend::Native),
    ] {
        let ctx = context(mode, backend, root.path());
        assert!(ctx.extension::<VoiceSttProbe>().is_none());
        assert_eq!(
            composed_llm_status(&ctx, &ai, Some(&enabled)).unwrap(),
            no_voice
        );
    }

    let hub = context(RunMode::Hub, RouteBackend::Native, root.path());
    let standalone = context(RunMode::Standalone, RouteBackend::Native, root.path());
    for ctx in [&hub, &standalone] {
        let absent = composed_llm_status(ctx, &ai, None).unwrap();
        assert_eq!(absent, no_voice);
        for (voice, stt, reason) in [
            (false, true, "voice.enabled is false."),
            (true, false, "voice.stt_enabled is false."),
        ] {
            let snapshot = composed_llm_status(ctx, &ai, Some(&active(voice, stt))).unwrap();
            assert_eq!(
                snapshot["capabilities"]["audio_transcribe"]["reason"],
                reason
            );
        }
        let missing = composed_llm_status(ctx, &ai, Some(&enabled)).unwrap();
        let transcribe = &missing["capabilities"]["audio_transcribe"];
        assert_eq!(transcribe["available"], false);
        assert_eq!(
            transcribe["bindings"][0]["metadata"]["runtime_available"],
            false
        );
    }

    #[cfg(unix)]
    {
        place_ffmpeg_sentinel(root.path());
        for ctx in [&hub, &standalone] {
            let ready = composed_llm_status(ctx, &ai, Some(&enabled)).unwrap();
            for capability in ["audio_transcribe", "audio_translate"] {
                let status = &ready["capabilities"][capability];
                assert_eq!(status["available"], true);
                assert!(status["reason"].is_null());
                assert_eq!(status["bindings"][0]["models"], json!(["tiny"]));
            }
        }
        assert!(!root.path().join("ffmpeg-ran").exists());
    }
}

#[test]
fn dormant_voice_has_no_effects() {
    let root = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    place_ffmpeg_sentinel(root.path());
    let ctx = context(RunMode::Hub, RouteBackend::Native, root.path());
    let ai = ai();
    let untouched = llm_status(&ai, &VoiceAudioStatus::default());
    assert_eq!(composed_llm_status(&ctx, &ai, None).unwrap(), untouched);
    assert!(!root.path().join("unused-home").exists());
    assert!(!root.path().join("ffmpeg-ran").exists());
    assert!(
        ctx.extension::<VoiceSttProbe>().is_some(),
        "Native Voice binds the dormant service"
    );
}
