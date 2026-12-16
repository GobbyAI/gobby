use std::cell::{Cell, RefCell};

use serde_json::{Value, json};

use super::*;

fn active(revision: i64, values: Value) -> ActiveState {
    let document = serde_json::from_value(json!({
        "desired_values": {
            "voice.enabled": false,
            "voice.whisper_model_size": "desired-only"
        },
        "active_values": values,
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
        "desired_bindings": {},
        "active_bindings": {}
    }))
    .expect("fixture matches active state document");
    ActiveState { revision, document }
}

fn bindings_with(reference: Value) -> Value {
    json!({
        "voice.enabled": true,
        "voice.openai_compatible_audio": [
            {"provider": "fallback", "url": "https://fallback.invalid/v1", "model": "one"},
            {"provider": "private", "url": "https://private.invalid/v1", "model": "two",
             "api_key": reference, "translation_enabled": false, "timeout_seconds": 5.0}
        ]
    })
}

#[test]
fn readiness_projects_active_values_and_preserves_endpoint_order() {
    assert!(
        AudioConfig::from_active(&active(1, json!({})))
            .unwrap()
            .is_none()
    );
    let config = AudioConfig::from_active(&active(2, bindings_with(json!("$secret:private_key"))))
        .unwrap()
        .expect("active Voice configuration");
    assert!(config.enabled && config.stt_enabled);
    assert_eq!(config.whisper_model, "base");
    assert_eq!(config.whisper_device, "auto");
    assert_eq!(config.whisper_compute_type, "int8");
    assert_eq!(config.compatible[0].provider, "fallback");
    assert!(config.compatible[0].transcription_enabled && config.compatible[0].translation_enabled);
    assert_eq!(config.compatible[0].timeout_seconds, 120.0);
    assert_eq!(config.compatible[1].provider, "private");
    assert!(!config.compatible[1].translation_enabled);
    assert_eq!(config.compatible[1].timeout_seconds, 5.0);
}

#[test]
fn readiness_probes_only_with_both_switches_on() {
    let mut config = AudioConfig {
        enabled: false,
        stt_enabled: true,
        whisper_model: "base".into(),
        whisper_device: "auto".into(),
        whisper_compute_type: "int8".into(),
        compatible: Vec::new(),
    };
    let calls = Cell::new(0);
    let ready = || {
        calls.set(calls.get() + 1);
        true
    };
    assert_eq!(
        config.whisper_availability(Some(&ready)),
        WhisperAvailability::VoiceDisabled
    );
    config.enabled = true;
    config.stt_enabled = false;
    assert_eq!(
        config.whisper_availability(Some(&ready)),
        WhisperAvailability::SttDisabled
    );
    assert_eq!(calls.get(), 0);
    config.stt_enabled = true;
    assert_eq!(
        config.whisper_availability(None),
        WhisperAvailability::RuntimeUnavailable
    );
    assert_eq!(
        config.whisper_availability(Some(&|| false)),
        WhisperAvailability::RuntimeUnavailable
    );
    assert_eq!(
        config.whisper_availability(Some(&ready)),
        WhisperAvailability::Available
    );
    assert_eq!(calls.get(), 1);
}

#[tokio::test]
async fn binding_resolves_only_named_credentials_and_preserves_order() {
    let reads = Cell::new(0);
    let names = RefCell::new(Vec::new());
    let bound = bind_compatible_from(
        async || {
            reads.set(reads.get() + 1);
            Ok(Some(active(7, bindings_with(json!("$secret:private_key")))))
        },
        async |name: &str| {
            names.borrow_mut().push(name.to_owned());
            Ok(Some("synthetic-bearer".into()))
        },
    )
    .await
    .expect("all credentials resolved");
    assert_eq!(reads.get(), 2);
    assert_eq!(names.into_inner(), vec!["private_key"]);
    assert_eq!(bound[0].endpoint.provider, "fallback");
    assert_eq!(bound[0].api_key(), None);
    assert_eq!(bound[1].endpoint.provider, "private");
    assert_eq!(bound[1].api_key(), Some("synthetic-bearer"));
}

#[tokio::test]
async fn binding_refuses_missing_credential_without_returning_endpoints() {
    let result = bind_compatible_from(
        async || Ok(Some(active(7, bindings_with(json!("$secret:absent"))))),
        async |_| Ok(None),
    )
    .await;
    assert!(matches!(
        result,
        Err(AudioConfigError::CredentialUnavailable)
    ));
}

#[tokio::test]
async fn binding_refuses_noncanonical_credential_before_lookup() {
    let result = bind_compatible_from(
        async || Ok(Some(active(7, bindings_with(json!("synthetic-plaintext"))))),
        async |_| panic!("noncanonical credential must be rejected before lookup"),
    )
    .await;
    assert!(matches!(result, Err(AudioConfigError::InvalidConfig)));
}

#[tokio::test]
async fn binding_refuses_credentials_after_active_revision_changes() {
    let revision = Cell::new(7);
    let result = bind_compatible_from(
        async || {
            Ok(Some(active(
                revision.get(),
                bindings_with(json!("$secret:key")),
            )))
        },
        async |_| {
            revision.set(8);
            Ok(Some("synthetic-bearer".into()))
        },
    )
    .await;
    assert!(matches!(result, Err(AudioConfigError::RevisionChanged)));
}

#[tokio::test]
async fn binding_refuses_empty_credential_before_releasing_endpoints() {
    let result = bind_compatible_from(
        async || Ok(Some(active(7, bindings_with(json!("$secret:empty"))))),
        async |_| Ok(Some(String::new())),
    )
    .await;
    assert!(matches!(
        result,
        Err(AudioConfigError::CredentialUnavailable)
    ));
}
