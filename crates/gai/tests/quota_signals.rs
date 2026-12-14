use chrono::DateTime;
use gobby_ai::providers::usage::{
    ComponentState, Instant, TranscriptQuotaSignal, fold_transcript_quota, reads_quota,
};
use serde_json::{Value, json};

fn reads(provider: &str, record: &Value) -> bool {
    let observed_at = DateTime::parse_from_rfc3339("2026-12-01T12:00:00Z")
        .unwrap()
        .to_utc();
    reads_quota(provider, record.as_object().unwrap(), observed_at)
}

pub(super) fn codex_rate_limits(rate_limits: Value) -> Value {
    json!({
        "type": "event_msg",
        "payload": {"type": "token_count", "rate_limits": rate_limits}
    })
}

pub(super) fn transcript_signal<'a>(
    record: &'a Value,
    observed_at: &str,
    cursor: u64,
) -> TranscriptQuotaSignal<'a> {
    TranscriptQuotaSignal {
        record: record.as_object().unwrap(),
        observed_at: DateTime::parse_from_rfc3339(observed_at).unwrap().to_utc(),
        cursor,
    }
}

#[test]
fn transcript_quota_keeps_newest_per_component_and_later_equal_time() {
    let initial = codex_rate_limits(json!({
        "primary": {"used_percent": 100, "window_minutes": 300},
        "secondary": {"used_percent": 40, "window_minutes": 10080}
    }));
    let older = codex_rate_limits(json!({
        "primary": {"used_percent": 90, "window_minutes": 300}
    }));
    let later = codex_rate_limits(json!({
        "primary": {"used_percent": 25, "window_minutes": 300}
    }));
    let latest_time = "2026-12-01T12:00:00Z";
    let observation = fold_transcript_quota(
        "codex",
        "session:8",
        &[
            transcript_signal(&initial, latest_time, 100),
            transcript_signal(&older, "2026-12-01T11:59:30Z", 200),
            transcript_signal(&later, latest_time, 300),
            transcript_signal(&older, "2026-12-01T11:59:30Z", 400),
        ],
    )
    .expect("folded quota observation");

    assert_eq!(observation.provider, "codex");
    assert_eq!(observation.source_version, "unknown");
    let components: Vec<_> = observation
        .components
        .iter()
        .map(|component| {
            (
                component.key.as_str(),
                component.window.as_ref().unwrap().used,
            )
        })
        .collect();
    assert_eq!(
        components,
        [
            ("codex|source:session:8|codex|w:300", 25.0),
            ("codex|source:session:8|codex|w:10080", 40.0),
        ]
    );
}

#[test]
fn transcript_quota_occurrence_distinguishes_stream_positions() {
    let record = json!({
        "status": "ERROR",
        "error": "Individual quota reached. Resets in 1m5s"
    });
    let observed_at = "2026-12-01T12:00:00Z";
    let first = fold_transcript_quota(
        "agy",
        "session:8",
        &[transcript_signal(&record, observed_at, 100)],
    )
    .expect("first quota observation");
    let second = fold_transcript_quota(
        "agy",
        "session:8",
        &[transcript_signal(&record, observed_at, 200)],
    )
    .expect("second quota observation");

    let first = &first.components[0];
    let second = &second.components[0];
    assert_eq!(first.key, "agy|source:session:8|agy|hard:individual_quota");
    assert_eq!(first.key, second.key);
    assert_eq!(first.state, ComponentState::Exhausted);
    assert_eq!(first.resets_at, Instant::parse("2026-12-01T12:01:05Z"));
    assert_ne!(first.occurrence, second.occurrence);
}

#[test]
fn transcript_quota_without_components_is_empty() {
    let record = codex_rate_limits(json!({}));
    assert!(fold_transcript_quota("codex", "session:8", &[]).is_none());
    assert!(
        fold_transcript_quota(
            "codex",
            "session:8",
            &[transcript_signal(&record, "2026-12-01T12:00:00Z", 100)],
        )
        .is_none()
    );
}

#[test]
fn reads_codex_primary_window() {
    let record = codex_rate_limits(json!({
        "primary": {"used_percent": 0, "window_minutes": 300}
    }));
    assert!(reads("codex", &record));
}

#[test]
fn reads_codex_secondary_window() {
    let record = codex_rate_limits(json!({
        "secondary": {"used_percent": 100, "window_minutes": 10080}
    }));
    assert!(reads("codex", &record));
}

#[test]
fn reads_codex_reached_type() {
    let record = codex_rate_limits(json!({
        "rate_limit_reached_type": "workspace_member_usage_limit_reached"
    }));
    assert!(reads("codex", &record));
}

#[test]
fn reads_codex_spend_control() {
    let record = codex_rate_limits(json!({"spend_control_reached": true}));
    assert!(reads("codex", &record));
}

#[test]
fn reads_codex_windowless_clear() {
    let record = codex_rate_limits(json!({
        "rate_limit_reached_type": null,
        "spend_control_reached": false
    }));
    assert!(reads("codex", &record));
}

#[test]
fn reads_codex_typed_completion_error() {
    let record = json!({
        "type": "event_msg",
        "payload": {
            "type": "task_complete",
            "error": {"codex_error_info": "usage_limit_exceeded"}
        }
    });
    assert!(reads("codex", &record));
}

#[test]
fn reads_agy_individual_quota_with_relative_reset() {
    let record = json!({
        "status": "ERROR",
        "error": "Individual quota reached. Resets in 1h2m3s"
    });
    assert!(reads("agy", &record));
}

#[test]
fn ignores_codex_payloads_without_a_valid_component() {
    for rate_limits in [
        json!({}),
        json!({"spend_control_reached": false}),
        json!({"rate_limit_reached_type": null}),
        json!({"rate_limit_reached_type": "unknown", "spend_control_reached": true}),
        json!({"spend_control_reached": "true"}),
        json!({"limit_id": "", "spend_control_reached": true}),
        json!({"primary": {"used_percent": "50", "window_minutes": 300}}),
        json!({"primary": {"used_percent": 101, "window_minutes": 300}}),
        json!({"primary": {"used_percent": 10, "window_minutes": true}}),
        json!({"primary": {"used_percent": 10, "window_minutes": 2147483648_i64}}),
        json!({
            "primary": {"used_percent": 20, "window_minutes": 300},
            "secondary": {"used_percent": 30, "window_minutes": 300}
        }),
        json!({
            "primary": {"used_percent": 20, "window_minutes": 300},
            "secondary": {"used_percent": 30, "window_minutes": 0}
        }),
    ] {
        let record = codex_rate_limits(rate_limits);
        assert!(!reads("codex", &record), "{record}");
    }
}

#[test]
fn ignores_wrong_envelopes_and_provider() {
    let agy = json!({
        "status": "ERROR",
        "error": "Individual quota reached. Resets in 1s"
    });
    let codex = codex_rate_limits(json!({"spend_control_reached": true}));
    assert!(!reads("codex", &agy));
    assert!(!reads("agy", &codex));
    assert!(!reads("CODEX", &codex));
    assert!(!reads("claude", &codex));
    let nested = json!({"type": "response_item", "payload": codex});
    assert!(!reads("codex", &nested));
    let wrong_error = json!({
        "type": "event_msg",
        "payload": {"type": "task_complete", "error": "usage_limit_exceeded"}
    });
    assert!(!reads("codex", &wrong_error));
}

#[test]
fn ignores_agy_errors_without_a_valid_reset() {
    for error in [
        "Other error. Resets in 1s",
        "Individual quota reached.",
        "Individual quota reached. Resets in 0s",
        "Individual quota reached. Resets in 999999999999999999999999h",
    ] {
        let record = json!({"status": "ERROR", "error": error});
        assert!(!reads("agy", &record), "{record}");
    }
    let wrong_status = json!({
        "status": "OK",
        "error": "Individual quota reached. Resets in 1s"
    });
    assert!(!reads("agy", &wrong_status));
}
