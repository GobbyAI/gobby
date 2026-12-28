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
use gobby_ai::llm::status::{VoiceAudioStatus, WhisperAvailability, llm_status};
use gobby_core::bootstrap::{RouteBackend, RunMode};
use gobby_core::family::websocket::{WsConnectionId, WsFrame, WsSendRefused};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::route_family::BoxFut;
use gobby_daemon::voice_audio::{bind_voice_probe, composed_llm_status, probed_voice_audio_status};
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use gobby_voice::VoiceSttProbe;
use gobby_voice::stream::{FrameReceipt, Listener, ListenerOutcome, ListenerStreams, ListenerWire};
use gobby_voice::stt::SttEngine;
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

#[tokio::test]
async fn status_looks_the_runtime_up_off_the_executor() {
    let executor = std::thread::current().id();
    for (voice, stt, availability) in [
        (false, true, WhisperAvailability::VoiceDisabled),
        (true, false, WhisperAvailability::SttDisabled),
    ] {
        let status = probed_voice_audio_status(Some(&active(voice, stt)), || {
            panic!("disabled speech recognition needs no lookup")
        })
        .await
        .unwrap();
        assert_eq!(status.whisper.unwrap().availability, availability);
    }

    let (looked_up, lookups) = std::sync::mpsc::channel();
    let status = probed_voice_audio_status(Some(&active(true, true)), move || {
        looked_up.send(std::thread::current().id()).unwrap();
        true
    })
    .await
    .unwrap();
    assert_eq!(
        status.whisper.unwrap().availability,
        WhisperAvailability::Available
    );
    let threads: Vec<_> = lookups.iter().collect();
    assert_eq!(threads.len(), 1);
    assert_ne!(
        threads[0], executor,
        "the lookup must not hold the executor"
    );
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

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn native_voice_composition_binds_one_lazy_engine() {
    let root = tempfile::tempdir().unwrap();
    place_ffmpeg_sentinel(root.path());
    for mode in [RunMode::Hub, RunMode::Standalone] {
        let native = context(mode, RouteBackend::Native, root.path());
        let http = native
            .extension::<Arc<dyn SttEngine>>()
            .expect("native voice must bind the shared STT engine");
        assert!(http.is_available());
        let proxy = context(mode, RouteBackend::Proxy, root.path());
        assert!(proxy.extension::<Arc<dyn SttEngine>>().is_none());
    }
    assert!(!root.path().join("unused-home").exists());
    assert!(!root.path().join("ffmpeg-ran").exists());
}

#[test]
fn wire_keeps_web_metadata_pcm_pair() {
    use base64::{Engine, engine::general_purpose::STANDARD};

    #[derive(Default)]
    struct WebWire {
        audio: Vec<(FrameReceipt, [WsFrame; 2])>,
    }

    impl ListenerWire for WebWire {
        fn send_audio(
            &mut self,
            receipt: FrameReceipt,
            frames: [WsFrame; 2],
        ) -> Result<(), WsSendRefused> {
            self.audio.push((receipt, frames));
            Ok(())
        }

        fn finish(&mut self, _: Listener, _: &str, _: ListenerOutcome) {}
    }

    let mut streams = ListenerStreams::default();
    let listener = streams
        .bind(WsConnectionId::new(1), Some("session"))
        .unwrap();
    // A new subscription starts with speech off; this listener asked for audio.
    assert!(streams.set_enabled(WsConnectionId::new(1), true));
    let corpus: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/contracts/voice/cases.json")).unwrap();
    let row = corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == "tts_order")
        .unwrap();
    let trace = row["trace"].as_array().unwrap();
    let conversation = trace[0]["payload"]["conversation_id"].as_str().unwrap();
    let mut reply = streams.begin_reply(
        "session",
        conversation,
        "reply",
        row["request"]["text"].as_str().unwrap(),
    );
    let mut wire = WebWire::default();
    let (pairs, remainder) = trace.as_chunks::<2>();
    assert!(remainder.is_empty());
    let pcm: Vec<_> = pairs
        .iter()
        .map(|pair| {
            STANDARD
                .decode(pair[1]["base64"].as_str().unwrap())
                .unwrap()
        })
        .collect();
    for (index, bytes) in pcm.iter().enumerate() {
        streams.push(&mut reply, 24_000, bytes, &mut wire);
        assert_eq!(wire.audio.len(), index + 1);
        streams.written(wire.audio[index].0);
    }
    assert_eq!(wire.audio.len() * 2, trace.len());
    for (((_, frames), pair), bytes) in wire.audio.iter().zip(pairs).zip(pcm) {
        let [WsFrame::Text(metadata), WsFrame::Binary(actual)] = frames else {
            panic!("expected metadata followed by PCM");
        };
        let metadata: serde_json::Value = serde_json::from_str(metadata).unwrap();
        let mut expected = pair[0]["payload"].clone();
        expected["session_id"] = json!("session");
        expected["reply_id"] = json!("reply");
        expected["subscription_generation"] = json!(listener.generation());
        assert_eq!(metadata, expected);
        assert_eq!(actual.as_slice(), bytes);
    }
}
