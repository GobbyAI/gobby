//! The codes and their limits, without a pane or a database.

use std::collections::HashSet;

use serde_json::json;

use super::search::ScreenText;
use super::*;

const LIFETIME: &str = "hooks.codex_window_code_lifetime_seconds";
const SEARCH: &str = "hooks.codex_window_search_seconds";
const FAILED_PROOFS: &str = "hooks.codex_window_failed_proofs";
const PANES: &str = "hooks.codex_window_panes_at_once";
const LINES: &str = "hooks.codex_window_screen_lines";

fn issue(codes: &WindowCodes, thread: &str) -> Arc<IssuedCode> {
    let owner = CodeOwner {
        thread: thread.into(),
        session: Uuid::from_u128(1),
        host_pid: 10,
        submitted_at: Utc::now(),
    };
    let code = codes.issue(owner, &WindowLimits::default());
    code.expect("a code for the thread")
}

fn read(key: &str, value: Value) -> Result<WindowLimits, &'static str> {
    WindowLimits::read(&Map::from_iter([(key.to_owned(), value)]))
}

/// P1, the code itself (FAIL at RED: the placeholder has spaces). 128 random bits need at least
/// 20 printable characters. One token without spaces survives a wrapped line.
#[tokio::test]
async fn a_code_is_one_long_random_token() {
    let codes = WindowCodes::default();
    let seen: HashSet<String> = (0..64)
        .map(|_| issue(&codes, "thread").text().to_owned())
        .collect();
    assert!(
        seen.iter()
            .all(|code| code.len() >= 20 && code.bytes().all(|byte| byte.is_ascii_alphanumeric()))
    );
    assert_eq!(seen.len(), 64, "every code is new");
}

/// S2 (FAIL at RED: nothing is spent). A code is spent once, and only while it is the thread's
/// newest. Another thread's code does not replace it.
#[tokio::test(start_paused = true)]
async fn a_code_is_spent_once_within_its_lifetime() {
    let codes = WindowCodes::default();
    let code = issue(&codes, "thread");
    let other = issue(&codes, "other");
    assert!(codes.spend(&code));
    assert!(!codes.spend(&code), "spent");
    assert!(codes.spend(&other));

    let older = issue(&codes, "thread");
    let newer = issue(&codes, "thread");
    assert!(!codes.spend(&older), "replaced");
    tokio::time::advance(WindowLimits::default().lifetime).await;
    assert!(!codes.spend(&newer), "past its lifetime");
}

/// S1 (FAIL at RED: every session has a later hook). A hook at the very moment of the code counts
/// as a later one.
#[tokio::test(start_paused = true)]
async fn a_hook_is_later_than_a_code_from_its_moment_on() {
    let codes = WindowCodes::default();
    let session = Uuid::from_u128(2);
    assert!(!codes.hook_since(session, Instant::now()), "no hook came");
    codes.hook_arrived(session);
    assert!(codes.hook_since(session, Instant::now()));
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(!codes.hook_since(session, Instant::now()));
}

/// K3 (FAIL at RED: both derive Debug).
#[tokio::test]
async fn debug_output_names_no_code_and_no_screen() {
    let code = issue(&WindowCodes::default(), "thread");
    assert!(!format!("{code:?}").contains(code.text()));
    let screen = ScreenText::new("private screen words".into());
    assert!(!format!("{screen:?}").contains("private"));
}

/// Config defaults (FAIL at RED: the search ends after two seconds).
#[test]
fn missing_limits_take_their_defaults() {
    let expected = WindowLimits {
        lifetime: Duration::from_secs(10),
        search: Duration::from_secs(8),
        failed_proofs: 3,
        panes_at_once: 4,
        screen_lines: 400,
    };
    assert_eq!(WindowLimits::default(), expected);
    assert_eq!(WindowLimits::read(&Map::new()), Ok(expected));
}

/// Config (FAIL at RED: every key is ignored). Each prompt reads the values as they are then, so
/// a change needs no restart.
#[test]
fn each_limit_follows_its_key() {
    let default = WindowLimits::default();
    let cases = [
        (
            LIFETIME,
            json!(20),
            WindowLimits {
                lifetime: Duration::from_secs(20),
                ..default
            },
        ),
        (
            SEARCH,
            json!(1.5),
            WindowLimits {
                search: Duration::from_millis(1_500),
                ..default
            },
        ),
        (
            FAILED_PROOFS,
            json!(5),
            WindowLimits {
                failed_proofs: 5,
                ..default
            },
        ),
        (
            PANES,
            json!(8),
            WindowLimits {
                panes_at_once: 8,
                ..default
            },
        ),
        (
            LINES,
            json!(200),
            WindowLimits {
                screen_lines: 200,
                ..default
            },
        ),
    ];
    for (key, value, expected) in cases {
        assert_eq!(read(key, value), Ok(expected), "{key}");
    }
}

/// Config (FAIL at RED: accepted). A limit of zero or less, or of another type, names its key.
#[test]
fn a_limit_out_of_range_names_its_key() {
    for key in [LIFETIME, SEARCH, FAILED_PROOFS, PANES, LINES] {
        for value in [json!(0), json!(-1), json!("3")] {
            assert_eq!(read(key, value.clone()), Err(key), "{key} = {value}");
        }
    }
}
