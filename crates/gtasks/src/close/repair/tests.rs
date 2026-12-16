use chrono::{DateTime, Utc};
use serde_json::json;

use super::{archived_reason, is_full_sha};

fn closed_at() -> DateTime<Utc> {
    "2026-01-01T00:05:00Z".parse().expect("instant")
}

fn snapshot(closed_at: &str, reason: serde_json::Value) -> String {
    json!({
        "kind": "legacy_close_reason_snapshot",
        "closed_at": closed_at,
        "closed_reason": reason,
    })
    .to_string()
}

#[test]
fn a_snapshot_of_this_closure_restores_its_original_reason() {
    let body = snapshot("2026-01-01T00:05:00+00:00", json!("wont_fix"));
    assert_eq!(
        archived_reason(&body, closed_at(), Some("wont_do")),
        Some(Some("wont_fix".to_owned()))
    );
    let unset = snapshot("2026-01-01T00:05:00+00:00", json!(null));
    assert_eq!(
        archived_reason(&unset, closed_at(), Some("done")),
        Some(None)
    );
}

#[test]
fn other_closures_and_mismatched_normalizations_are_skipped() {
    let later = snapshot("2026-01-01T00:06:00+00:00", json!("obsolete"));
    assert_eq!(archived_reason(&later, closed_at(), Some("moot")), None);
    let naive = snapshot("2026-01-01T00:05:00", json!("obsolete"));
    assert_eq!(archived_reason(&naive, closed_at(), Some("moot")), None);
    let renormalized = snapshot("2026-01-01T00:05:00Z", json!("duplicate"));
    assert_eq!(
        archived_reason(&renormalized, closed_at(), Some("done")),
        None
    );
    let typed = snapshot("2026-01-01T00:05:00Z", json!(3));
    assert_eq!(archived_reason(&typed, closed_at(), Some("done")), None);
    assert_eq!(archived_reason("not json", closed_at(), Some("done")), None);
}

#[test]
fn only_a_full_lowercase_sha1_is_a_repair_candidate() {
    assert!(is_full_sha("427e27558468e475b080b5455c10a46e38c1733b"));
    assert!(!is_full_sha("427e27558468"));
    assert!(!is_full_sha("427E27558468E475B080B5455C10A46E38C1733B"));
    assert!(!is_full_sha(&"a".repeat(64)));
}
