//! The native failure cache reuses a rollout prefix only while its length and the SHA-256 of
//! the bytes read again through the same handle still match; every other read rescans from
//! byte 0 and answers exactly as a cold scan would.

use std::collections::BTreeSet;
use std::io::Cursor;

use gobby_sessions::execution_chain::native_exec_failures::{
    NativeFailureCache, NativeFailureReceipts,
};
use gobby_sessions::execution_chain::rollout_prefix::ROLLOUT_READER_MAX_ENTRIES;
use serde_json::json;

fn receipt(call_id: &str, failed: bool) -> String {
    let output = if failed {
        json!([
            {"type": "input_text", "text": "Script failed\nWall time 0.1 seconds\nOutput:\n"},
            {"type": "input_text", "text": "Script error:\nexec_command failed: CreateProcess"}
        ])
    } else {
        json!([{"type": "input_text", "text": "Script completed"}])
    };
    format!(
        "{}\n",
        json!({
            "timestamp": "2026-07-18T21:00:00Z",
            "type": "response_item",
            "payload": {"type": "custom_tool_call_output", "call_id": call_id, "output": output}
        })
    )
}

fn ids(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

fn cold(rollout: &str, candidates: &BTreeSet<String>) -> Option<BTreeSet<String>> {
    NativeFailureReceipts::default()
        .try_failed_native_outer_calls(&mut Cursor::new(rollout), candidates)
}

fn warm(
    cache: &NativeFailureCache,
    path: &str,
    rollout: &str,
    candidates: &BTreeSet<String>,
) -> Option<BTreeSet<String>> {
    cache.try_failed_native_outer_calls(path, &mut Cursor::new(rollout), candidates)
}

#[test]
fn an_appended_rollout_reuses_the_verified_prefix() {
    let cache = NativeFailureCache::default();
    let candidates = ids(&["first", "second", "healthy"]);
    let mut rollout = receipt("first", true) + &receipt("healthy", false);
    assert_eq!(
        warm(&cache, "rollout", &rollout, &candidates),
        cold(&rollout, &candidates)
    );
    assert_eq!(
        cache.verified_len("rollout"),
        Some(rollout.len() as u64),
        "the scan keeps its verified prefix"
    );

    rollout.push_str(&receipt("second", true));
    let appended = warm(&cache, "rollout", &rollout, &candidates);
    assert_eq!(appended, cold(&rollout, &candidates));
    assert_eq!(appended, Some(ids(&["first", "second"])));
    assert_eq!(cache.verified_len("rollout"), Some(rollout.len() as u64));
}

#[test]
fn a_rewritten_prefix_of_the_same_length_rescans() {
    let cache = NativeFailureCache::default();
    let candidates = ids(&["aaaaa", "bbbbb"]);
    let original = receipt("aaaaa", true);
    assert_eq!(
        warm(&cache, "rollout", &original, &candidates),
        Some(ids(&["aaaaa"]))
    );

    let rewritten = receipt("bbbbb", true);
    assert_eq!(
        rewritten.len(),
        original.len(),
        "the rewrite keeps the length"
    );
    let rescanned = warm(&cache, "rollout", &rewritten, &candidates);
    assert_eq!(rescanned, cold(&rewritten, &candidates));
    assert_eq!(rescanned, Some(ids(&["bbbbb"])));
}

#[test]
fn a_truncated_rollout_rescans() {
    let cache = NativeFailureCache::default();
    let candidates = ids(&["first", "second"]);
    let full = receipt("first", true) + &receipt("second", true);
    assert_eq!(
        warm(&cache, "rollout", &full, &candidates),
        Some(ids(&["first", "second"]))
    );

    let truncated = receipt("second", true);
    let rescanned = warm(&cache, "rollout", &truncated, &candidates);
    assert_eq!(rescanned, cold(&truncated, &candidates));
    assert_eq!(rescanned, Some(ids(&["second"])));
}

#[test]
fn the_cache_keeps_the_64_most_recently_used_rollouts() {
    let cache = NativeFailureCache::default();
    let candidates = ids(&["failed"]);
    let rollout = receipt("failed", true);
    let path = |index: usize| format!("rollout-{index}");
    for index in 0..ROLLOUT_READER_MAX_ENTRIES {
        warm(&cache, &path(index), &rollout, &candidates);
    }
    warm(&cache, &path(0), &rollout, &candidates);
    warm(
        &cache,
        &path(ROLLOUT_READER_MAX_ENTRIES),
        &rollout,
        &candidates,
    );

    assert_eq!(
        cache.verified_len(&path(1)),
        None,
        "the least recently used rollout is evicted"
    );
    assert_eq!(
        cache.verified_len(&path(0)),
        Some(rollout.len() as u64),
        "a refreshed rollout is kept"
    );
    assert_eq!(
        warm(&cache, &path(1), &rollout, &candidates),
        Some(ids(&["failed"])),
        "an evicted rollout rescans from byte 0"
    );
}
