use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use serde_json::{Map, Value, json};

use crate::auth_family::limiter::{
    KeyConfig, LoginLimiter, MonotonicClock, TAILSCALE_LOGIN_HEADER, lockout_response,
    login_client_key, normalize_tailscale_login,
};
use crate::ui_serving::config::UiSettings;

/// A monotonic clock the test moves by hand.
#[derive(Clone)]
struct TestClock(Arc<Mutex<Instant>>);

impl TestClock {
    fn advance(&self, by: Duration) {
        let mut now = self.0.lock().expect("test clock");
        *now += by;
    }
}

impl MonotonicClock for TestClock {
    fn now(&self) -> Instant {
        *self.0.lock().expect("test clock")
    }
}

fn limiter() -> (LoginLimiter<TestClock>, TestClock) {
    let clock = TestClock(Arc::new(Mutex::new(Instant::now())));
    (LoginLimiter::with_clock(clock.clone()), clock)
}

fn fail(limiter: &LoginLimiter<TestClock>, client_id: &str, times: usize) {
    for _ in 0..times {
        limiter.record_failure(client_id);
    }
}

/// Fill the map with `count` other clients, one failure each.
fn fill(limiter: &LoginLimiter<TestClock>, prefix: &str, count: usize) {
    for index in 0..count {
        limiter.record_failure(&format!("{prefix}{index}"));
    }
}

/// The fifth failure sets a 60 s lock; the four before it leave the client free
/// (`src/gobby/servers/routes/auth.py:66-79`; `tests/servers/routes/test_auth_routes.py:137-149`).
#[test]
fn fifth_failure_locks_for_60s() {
    let (limiter, _clock) = limiter();
    fail(&limiter, "peer:127.0.0.1", 4);
    assert_eq!(limiter.retry_after("peer:127.0.0.1"), None);
    fail(&limiter, "peer:127.0.0.1", 1);
    assert_eq!(limiter.retry_after("peer:127.0.0.1"), Some(60));
}

/// From the sixth request the locked client is answered 429, and reading the lock does
/// not extend it: only `record_failure` writes `locked_until`
/// (`src/gobby/servers/routes/auth.py:53-64`, `:141-143`).
#[test]
fn sixth_answers_429_without_extending() {
    let (limiter, clock) = limiter();
    fail(&limiter, "peer:127.0.0.1", 5);
    let wait = limiter
        .retry_after("peer:127.0.0.1")
        .expect("locked after five failures");
    assert_eq!(
        lockout_response(wait).status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    clock.advance(Duration::from_secs(10));
    assert_eq!(limiter.retry_after("peer:127.0.0.1"), Some(50));
    clock.advance(Duration::from_secs(20));
    assert_eq!(limiter.retry_after("peer:127.0.0.1"), Some(30));
}

/// `Retry-After` is `math.ceil(locked_until - now)`, and the lock holds only while
/// `locked_until > now`, so at exactly 60 s the request proceeds
/// (`src/gobby/servers/routes/auth.py:59-61`).
#[test]
fn retry_after_ceiling() {
    let (limiter, clock) = limiter();
    fail(&limiter, "peer:127.0.0.1", 5);
    let mut seen = Vec::new();
    for micros in [500_000, 500_000, 58_001_000, 998_999, 1] {
        clock.advance(Duration::from_micros(micros));
        seen.push(limiter.retry_after("peer:127.0.0.1"));
    }
    assert_eq!(seen, [Some(60), Some(59), Some(1), Some(1), None]);
}

/// A read after the lock expires deletes the entry, so the budget restarts at the lock's
/// end and not at the window's (`src/gobby/servers/routes/auth.py:62-63`).
#[test]
fn expired_lock_deleted_on_read() {
    let (limiter, clock) = limiter();
    fail(&limiter, "peer:127.0.0.1", 5);
    clock.advance(Duration::from_secs(60));
    assert_eq!(limiter.retry_after("peer:127.0.0.1"), None);
    fail(&limiter, "peer:127.0.0.1", 4);
    assert_eq!(limiter.retry_after("peer:127.0.0.1"), None);
    fail(&limiter, "peer:127.0.0.1", 1);
    assert_eq!(limiter.retry_after("peer:127.0.0.1"), Some(60));
}

/// `record_failure` never deletes: an expired lock nobody has read still counts its
/// attempts, so the next failure locks again (`src/gobby/servers/routes/auth.py:70-71`).
#[test]
fn expired_lock_without_read_rearms_on_next_failure() {
    let (limiter, clock) = limiter();
    fail(&limiter, "peer:127.0.0.1", 5);
    clock.advance(Duration::from_secs(61));
    fail(&limiter, "peer:127.0.0.1", 1);
    assert_eq!(limiter.retry_after("peer:127.0.0.1"), Some(60));
}

/// A failure recorded while locked (a request that passed the pre-check before the lock
/// was set) re-arms the lock from its own time (`src/gobby/servers/routes/auth.py:71`).
#[test]
fn failure_while_locked_rearms_lock() {
    let (limiter, clock) = limiter();
    fail(&limiter, "peer:127.0.0.1", 5);
    clock.advance(Duration::from_secs(30));
    fail(&limiter, "peer:127.0.0.1", 1);
    assert_eq!(limiter.retry_after("peer:127.0.0.1"), Some(60));
}

/// The window slides from the latest failure: failures 299 s apart keep counting
/// (`src/gobby/servers/routes/auth.py:70`, `:74`).
#[test]
fn sliding_window() {
    let (limiter, clock) = limiter();
    fail(&limiter, "peer:127.0.0.1", 1);
    for _ in 0..3 {
        clock.advance(Duration::from_secs(299));
        fail(&limiter, "peer:127.0.0.1", 1);
    }
    clock.advance(Duration::from_secs(299));
    assert_eq!(limiter.retry_after("peer:127.0.0.1"), None);
    fail(&limiter, "peer:127.0.0.1", 1);
    assert_eq!(limiter.retry_after("peer:127.0.0.1"), Some(60));
}

/// A failure 300 s or more after the latest one restarts the count at 1, since the
/// count continues only while `expires_at > now` (`src/gobby/servers/routes/auth.py:70`).
#[test]
fn window_restarts_at_300s() {
    let (limiter, clock) = limiter();
    fail(&limiter, "peer:127.0.0.1", 4);
    clock.advance(Duration::from_secs(300));
    fail(&limiter, "peer:127.0.0.1", 4);
    assert_eq!(limiter.retry_after("peer:127.0.0.1"), None);
    fail(&limiter, "peer:127.0.0.1", 1);
    assert_eq!(limiter.retry_after("peer:127.0.0.1"), Some(60));
}

/// An unlocked read inside the window keeps the count
/// (`src/gobby/servers/routes/auth.py:62-64`).
#[test]
fn unlocked_read_keeps_count() {
    let (limiter, clock) = limiter();
    fail(&limiter, "peer:127.0.0.1", 4);
    clock.advance(Duration::from_secs(10));
    assert_eq!(limiter.retry_after("peer:127.0.0.1"), None);
    fail(&limiter, "peer:127.0.0.1", 1);
    assert_eq!(limiter.retry_after("peer:127.0.0.1"), Some(60));
}

/// A successful verification resets the client
/// (`src/gobby/servers/routes/auth.py:81-83`, `:154`;
/// `tests/servers/routes/test_auth_routes.py:234-246`).
#[test]
fn reset_clears_failures() {
    let (limiter, _clock) = limiter();
    fail(&limiter, "peer:127.0.0.1", 4);
    limiter.reset("peer:127.0.0.1");
    fail(&limiter, "peer:127.0.0.1", 4);
    assert_eq!(limiter.retry_after("peer:127.0.0.1"), None);
}

/// `reset` pops whatever the lock state, so a success that completes while another
/// request set the lock clears it (`src/gobby/servers/routes/auth.py:81-83`).
#[test]
fn reset_during_lock() {
    let (limiter, _clock) = limiter();
    fail(&limiter, "peer:127.0.0.1", 5);
    limiter.reset("peer:127.0.0.1");
    assert_eq!(limiter.retry_after("peer:127.0.0.1"), None);
    fail(&limiter, "peer:127.0.0.1", 4);
    assert_eq!(limiter.retry_after("peer:127.0.0.1"), None);
    fail(&limiter, "peer:127.0.0.1", 1);
    assert_eq!(limiter.retry_after("peer:127.0.0.1"), Some(60));
}

/// Each key keeps its own count: distinct forwarded peers keep distinct buckets
/// (`tests/servers/routes/test_api_key_routes.py:149-157`).
#[test]
fn clients_counted_apart() {
    let (limiter, _clock) = limiter();
    fail(&limiter, "peer:192.0.2.10", 5);
    assert_eq!(limiter.retry_after("peer:192.0.2.10"), Some(60));
    assert_eq!(limiter.retry_after("peer:192.0.2.20"), None);
}

/// Past 1024 clients the least recently touched entry is dropped whatever its lock, so
/// a locked client inserted first loses its lock while an unlocked one after it keeps
/// its count (`src/gobby/servers/routes/auth.py:77-79`).
#[test]
fn oldest_evicted_whatever_lock() {
    let (limiter, _clock) = limiter();
    fail(&limiter, "peer:locked", 5);
    fail(&limiter, "peer:unlocked", 1);
    fill(&limiter, "peer:other-", 1022);
    fail(&limiter, "peer:overflow", 1);
    assert_eq!(limiter.retry_after("peer:locked"), None);
    fail(&limiter, "peer:unlocked", 4);
    assert_eq!(limiter.retry_after("peer:unlocked"), Some(60));
}

/// A locked read moves the client to the end, so the next-oldest goes instead, and 1024
/// entries are all kept (`src/gobby/servers/routes/auth.py:59-61`, `:77-79`).
#[test]
fn lru_touch_on_locked_read() {
    let (limiter, _clock) = limiter();
    fail(&limiter, "peer:locked", 5);
    fail(&limiter, "peer:next", 1);
    fill(&limiter, "peer:other-", 1022);
    assert_eq!(limiter.retry_after("peer:locked"), Some(60));
    fail(&limiter, "peer:overflow", 1);
    assert_eq!(limiter.retry_after("peer:locked"), Some(60));
    fail(&limiter, "peer:next", 4);
    assert_eq!(limiter.retry_after("peer:next"), None);
}

/// An unlocked read does not touch: the client stays oldest and is the one dropped
/// (`src/gobby/servers/routes/auth.py:62-64`).
#[test]
fn unlocked_read_does_not_touch() {
    let (limiter, clock) = limiter();
    fail(&limiter, "peer:first", 1);
    fill(&limiter, "peer:other-", 1023);
    clock.advance(Duration::from_secs(1));
    assert_eq!(limiter.retry_after("peer:first"), None);
    fail(&limiter, "peer:overflow", 1);
    fail(&limiter, "peer:first", 4);
    assert_eq!(limiter.retry_after("peer:first"), None);
}

/// The 429 body and header as Python's `login_lockout_response` renders them
/// (`src/gobby/servers/routes/auth.py:124-129`; `tests/contracts/v3/auth_login_locked.json:91-101`).
#[tokio::test]
async fn lockout_response_matches_corpus() {
    let response = lockout_response(60);
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .map(HeaderValue::as_bytes),
        Some(&b"application/json"[..])
    );
    assert_eq!(
        response
            .headers()
            .get("retry-after")
            .map(HeaderValue::as_bytes),
        Some(&b"60"[..])
    );
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("lockout body");
    assert_eq!(
        &body[..],
        br#"{"ok":false,"error":"Too many failed login attempts"}"#
    );
}

// Client keys. Every digest below is Python's `_login_client_id` output for the same
// request, read through Starlette's `Request` (`src/gobby/servers/routes/auth.py:99-121`).

const LOGIN_ALICE: &str =
    "tailscale:ff8d9819fc0e12bf0d24892e45987e249a28dce836a85cad60e28eaaa8c6d976";
/// sha256 of `alice`.
const BARE_ALICE: &str =
    "tailscale:2bd806c97f0e00af1a1fc3328fa763a9269723c8db8fac4f93af71db186d6e90";
/// sha256 of the empty string.
const EMPTY_LOGIN: &str =
    "tailscale:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn values(document: Value) -> Map<String, Value> {
    match document {
        Value::Object(map) => map,
        other => panic!("active values are an object, not {other}"),
    }
}

fn tailnet() -> UiSettings {
    UiSettings::from_values(&values(json!({ "ui_exposure.mode": "tailnet" })))
}

fn login_header(value: &[u8]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static(TAILSCALE_LOGIN_HEADER),
        HeaderValue::from_bytes(value).expect("a valid header value"),
    );
    headers
}

fn peer(text: &str) -> Option<IpAddr> {
    Some(text.parse().expect("an IP address"))
}

fn key(settings: &UiSettings, bind_host: &str, peer_ip: &str, login: &[u8]) -> String {
    login_client_key(
        peer(peer_ip),
        &login_header(login),
        Some(KeyConfig {
            settings,
            bind_host,
        }),
    )
}

/// A loopback peer relaying a Tailscale login keys by the login alone, case folded, so
/// each user keeps a bucket and loopback peers share it
/// (`tests/servers/routes/test_auth_routes.py:151-177`).
#[test]
fn tailscale_key_per_login_on_loopback_peer() {
    let settings = tailnet();
    assert_eq!(
        key(&settings, "127.0.0.1", "127.0.0.1", b"alice@example.com"),
        LOGIN_ALICE
    );
    assert_eq!(
        key(&settings, "127.0.0.1", "127.0.0.1", b"Alice@Example.COM"),
        LOGIN_ALICE
    );
    assert_eq!(
        key(&settings, "127.0.0.1", "::1", b"alice@example.com"),
        LOGIN_ALICE
    );
    assert_eq!(
        key(&settings, "127.0.0.1", "127.0.0.2", b"alice@example.com"),
        LOGIN_ALICE
    );
    assert_ne!(
        key(&settings, "127.0.0.1", "127.0.0.1", b"bob@example.com"),
        LOGIN_ALICE
    );
}

/// The login key needs tailnet exposure, a loopback peer, a non-empty header and no LAN
/// dev UI; dropping any one keys by peer (`src/gobby/servers/routes/auth.py:112-121`).
#[test]
fn tailnet_key_requires_all_four() {
    let settings = tailnet();
    let off = UiSettings::from_values(&Map::new());
    let keys = [
        key(&settings, "127.0.0.1", "127.0.0.1", b"alice@example.com"),
        key(&off, "127.0.0.1", "127.0.0.1", b"alice@example.com"),
        key(&settings, "127.0.0.1", "192.0.2.10", b"alice@example.com"),
        key(&settings, "127.0.0.1", "127.0.0.1", b""),
        key(&settings, "192.168.1.20", "127.0.0.1", b"alice@example.com"),
    ];
    assert_eq!(
        keys,
        [
            LOGIN_ALICE,
            "peer:127.0.0.1",
            "peer:192.0.2.10",
            "peer:127.0.0.1",
            "peer:127.0.0.1",
        ]
    );
    let absent = login_client_key(
        peer("127.0.0.1"),
        &HeaderMap::new(),
        Some(KeyConfig {
            settings: &settings,
            bind_host: "127.0.0.1",
        }),
    );
    assert_eq!(absent, "peer:127.0.0.1");
}

/// A non-loopback peer cannot choose its bucket with the header
/// (`tests/servers/routes/test_auth_routes.py:212-232`).
#[test]
fn non_loopback_peer_spoof_refused() {
    let settings = tailnet();
    for login in [&b"a@example.com"[..], b"b@example.com", b"c@example.com"] {
        assert_eq!(
            key(&settings, "127.0.0.1", "203.0.113.10", login),
            "peer:203.0.113.10"
        );
    }
}

/// Behind a LAN dev UI every browser arrives from loopback, so the header is ignored:
/// a non-loopback bind with UI host `localhost` (UI disabled), or a non-loopback UI host
/// (`tests/servers/routes/test_auth_routes.py:179-210`; `src/gobby/servers/routes/auth.py:109-111`).
#[test]
fn lan_dev_ui_spoof_refused() {
    let settings = tailnet();
    let lan_host = UiSettings::from_values(&values(json!({
        "ui_exposure.mode": "tailnet",
        "ui.host": "0.0.0.0",
    })));
    for login in [&b"a@example.com"[..], b"b@example.com"] {
        assert_eq!(
            key(&settings, "192.168.1.20", "127.0.0.1", login),
            "peer:127.0.0.1"
        );
        assert_eq!(
            key(&lan_host, "127.0.0.1", "127.0.0.1", login),
            "peer:127.0.0.1"
        );
    }
}

/// The LAN guard compares `ui.host` to `localhost` exactly before the loopback check
/// casefolds, and an empty host is no address (`src/gobby/config/ui.py:21-29`, `:38-47`).
#[test]
fn lan_guard_exact_localhost_compare() {
    let upper = UiSettings::from_values(&values(json!({
        "ui_exposure.mode": "tailnet",
        "ui.host": "LOCALHOST",
    })));
    let empty = UiSettings::from_values(&values(json!({
        "ui_exposure.mode": "tailnet",
        "ui.host": "",
    })));
    assert_eq!(
        key(&upper, "0.0.0.0", "127.0.0.1", b"alice@example.com"),
        LOGIN_ALICE
    );
    assert_eq!(
        key(&empty, "127.0.0.1", "127.0.0.1", b"alice@example.com"),
        "peer:127.0.0.1"
    );
}

/// The LAN guard reads `ui.host` and `bind_host` only, not `ui.enabled` or `ui.mode`
/// (`src/gobby/servers/routes/auth.py:109-111`).
#[test]
fn lan_guard_ignores_ui_enabled_and_mode() {
    let running = UiSettings::from_values(&values(json!({
        "ui_exposure.mode": "tailnet",
        "ui.enabled": true,
        "ui.mode": "dev",
    })));
    assert_eq!(
        key(&running, "127.0.0.1", "127.0.0.1", b"alice@example.com"),
        LOGIN_ALICE
    );
    assert_eq!(
        key(&running, "192.168.1.20", "127.0.0.1", b"alice@example.com"),
        "peer:127.0.0.1"
    );
}

/// With no configuration the key is the peer, header or not
/// (`src/gobby/servers/routes/auth.py:109`, `:112`).
#[test]
fn no_config_keys_by_peer() {
    let key = login_client_key(peer("127.0.0.1"), &login_header(b"alice@example.com"), None);
    assert_eq!(key, "peer:127.0.0.1");
}

/// A request with no peer keys as `peer:unknown`, which is not loopback
/// (`src/gobby/servers/routes/auth.py:106`).
#[test]
fn missing_peer_keys_unknown() {
    let settings = tailnet();
    let key = login_client_key(
        None,
        &login_header(b"alice@example.com"),
        Some(KeyConfig {
            settings: &settings,
            bind_host: "127.0.0.1",
        }),
    );
    assert_eq!(key, "peer:unknown");
}

/// The peer is rendered as the front door forwards it to Python, which uvicorn's proxy
/// rewrite makes `request.client.host`: IPv4-mapped addresses in IPv4 form, IPv6 in
/// lowercase compressed form (`crates/gdaemon/src/front_door/mod.rs`, `observe_peer`).
#[test]
fn peer_key_renders_ip_as_front_door_forwards() {
    let off = UiSettings::from_values(&Map::new());
    let settings = tailnet();
    assert_eq!(
        key(&off, "127.0.0.1", "::ffff:192.0.2.10", b"alice@example.com"),
        "peer:192.0.2.10"
    );
    assert_eq!(
        key(&off, "127.0.0.1", "2001:DB8:0:0::1", b"alice@example.com"),
        "peer:2001:db8::1"
    );
    assert_eq!(
        key(
            &settings,
            "127.0.0.1",
            "::ffff:127.0.0.1",
            b"alice@example.com"
        ),
        LOGIN_ALICE
    );
}

/// A whitespace-only header is truthy, strips to empty and keys to sha256 of nothing
/// (`src/gobby/servers/routes/auth.py:116`, `:119`).
#[test]
fn whitespace_only_header_keys_empty_digest() {
    let settings = tailnet();
    assert_eq!(
        key(&settings, "127.0.0.1", "127.0.0.1", b"   "),
        EMPTY_LOGIN
    );
}

/// Starlette decodes header bytes as latin-1 before strip and casefold, then the key
/// hashes the UTF-8 of the result: `Stra\xdfe` is `Straße`, while UTF-8 `Straße` is
/// `StraÃ\x9fe`, and latin-1 `\x85` and `\xa0` are stripped.
#[test]
fn header_read_as_latin1() {
    let settings = tailnet();
    assert_eq!(
        key(&settings, "127.0.0.1", "127.0.0.1", b"Stra\xdfe"),
        "tailscale:16d96952087774fee069b7585d3991b24d90c181c09b2129b4908c35baa7f0c0"
    );
    assert_eq!(
        key(&settings, "127.0.0.1", "127.0.0.1", "Straße".as_bytes()),
        "tailscale:28a6948c60b106f4a93a1fbf88d6eb6344dc14b72470976cbc98fdbad9dd6674"
    );
    assert_eq!(
        key(&settings, "127.0.0.1", "127.0.0.1", b" \t\x85Alice\xa0 "),
        BARE_ALICE
    );
}

/// `Headers.get` matches the name in any case and returns the first of repeated values.
#[test]
fn first_header_value_read() {
    let settings = tailnet();
    let mut headers = HeaderMap::new();
    let name = HeaderName::from_bytes(b"Tailscale-User-Login").expect("a header name");
    headers.append(name.clone(), HeaderValue::from_static("first"));
    headers.append(name, HeaderValue::from_static("second"));
    let key = login_client_key(
        peer("127.0.0.1"),
        &headers,
        Some(KeyConfig {
            settings: &settings,
            bind_host: "127.0.0.1",
        }),
    );
    assert_eq!(
        key,
        "tailscale:a7937b64b8caa58f03721bb6bacf5c78cb235febe0e70b1b84cd99541461a08e"
    );
}

/// Python's `str.strip` then `str.casefold`: U+001C to U+001F and U+0085 are stripped,
/// U+200B is kept, and sharp s folds to `ss` (`src/gobby/servers/routes/auth.py:119`).
#[test]
fn normalize_vectors() {
    let vectors = [
        ("\u{1c}\u{1d}\u{1e}\u{1f}Alice\u{85}", "alice"),
        ("\u{200b}Bob", "\u{200b}bob"),
        ("Straße", "strasse"),
        ("\u{a0}\u{2028}Carol\u{3000}\t", "carol"),
        ("  ", ""),
    ];
    for (raw, normalized) in vectors {
        assert_eq!(normalize_tailscale_login(raw), normalized, "{raw:?}");
    }
}
