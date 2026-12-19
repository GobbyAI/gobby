//! Teams webhook vectors. `fixtures/teams_webhook.json` holds requests signed with
//! throwaway keys and what Python's `TeamsAdapter.verify_webhook` answered for each. The
//! tokens are kept in parts, and no private key is stored.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gobby_comms::adapter::{AdapterCall, AdapterError, SecretLookup};
use gobby_comms::teams_webhook::{
    TEAMS_KEYS_COOLDOWN, TEAMS_KEYS_LIFETIME, TEAMS_KEYS_TIMEOUT, TEAMS_KEYS_URL, TeamsKeySource,
    TeamsWebhookVerifier,
};
use gobby_comms::webhook::{WEBHOOK_VERIFICATION_TIMEOUT, WebhookRefusal, verify_webhook};
use serde_json::{Value, json};

/// Answers each fetch with the next reply, and repeats the last one.
struct Keys {
    replies: Mutex<VecDeque<Result<Value, AdapterError>>>,
    fetches: Mutex<usize>,
    delay: Duration,
}

impl Keys {
    fn new(replies: impl IntoIterator<Item = Result<Value, AdapterError>>) -> Arc<Self> {
        Self::delayed(replies, Duration::ZERO)
    }

    fn delayed(
        replies: impl IntoIterator<Item = Result<Value, AdapterError>>,
        delay: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into_iter().collect()),
            fetches: Mutex::new(0),
            delay,
        })
    }

    fn fetches(&self) -> usize {
        *self.fetches.lock().expect("the count")
    }
}

impl TeamsKeySource for Keys {
    fn fetch(&self) -> AdapterCall<'_, Value> {
        Box::pin(async {
            *self.fetches.lock().expect("the count") += 1;
            tokio::time::sleep(self.delay).await;
            let mut replies = self.replies.lock().expect("the replies");
            if replies.len() > 1 {
                replies.pop_front().expect("a reply")
            } else {
                replies.front().cloned().expect("a reply")
            }
        })
    }
}

fn down() -> Result<Value, AdapterError> {
    Err(AdapterError::Transient("down".to_owned()))
}

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/teams_webhook.json")).expect("the fixture is JSON")
}

/// The fixture's key set, or only its keys with these IDs.
fn key_set(ids: &[&str]) -> Result<Value, AdapterError> {
    let mut set = fixture()["key_set"].clone();
    if !ids.is_empty() {
        let keys = set["keys"].as_array_mut().expect("the keys");
        keys.retain(|key| ids.iter().any(|id| key["kid"] == **id));
        assert_eq!(keys.len(), ids.len());
    }
    Ok(set)
}

fn text<'a>(value: &'a Value, field: &str) -> &'a str {
    value[field].as_str().expect("a text field")
}

struct Request {
    body: Vec<u8>,
    headers: Vec<(String, String)>,
}

impl Request {
    fn of(case: &Value) -> Self {
        let token = format!(
            "{}{}.{}.{}",
            text(case, "scheme"),
            URL_SAFE_NO_PAD.encode(text(case, "header")),
            URL_SAFE_NO_PAD.encode(text(case, "claims")),
            text(case, "signature"),
        );
        Self {
            body: text(case, "body").as_bytes().to_vec(),
            headers: vec![
                ("Content-Type".to_owned(), "application/json".to_owned()),
                ("Authorization".to_owned(), token),
            ],
        }
    }

    fn named(name: &str) -> Self {
        let fixture = fixture();
        let cases = fixture["cases"].as_array().expect("the cases");
        Self::of(
            cases
                .iter()
                .find(|case| case["name"] == name)
                .expect("the named case"),
        )
    }

    async fn accepted_by(&self, verifier: &TeamsWebhookVerifier) -> bool {
        verifier.verify(&self.body, &self.headers, now()).await
    }
}

fn now() -> SystemTime {
    let seconds = fixture()["now"].as_u64().expect("the time");
    SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
}

fn verifier(keys: &Arc<Keys>) -> TeamsWebhookVerifier {
    TeamsWebhookVerifier::new(text(&fixture(), "app_id"), keys.clone())
}

#[tokio::test]
async fn each_request_gets_pythons_answer() {
    assert_eq!(
        TEAMS_KEYS_URL,
        "https://login.botframework.com/v1/.well-known/keys"
    );
    let fixture = fixture();
    let cases = fixture["cases"].as_array().expect("the cases");
    let mut differing = Vec::new();
    for case in cases {
        let accepted = Request::of(case)
            .accepted_by(&verifier(&Keys::new([key_set(&[])])))
            .await;
        if case["expected"] != accepted {
            differing.push(text(case, "name"));
        }
    }
    assert_eq!((cases.len(), differing), (78, vec![]));
}

/// Python accepts each of these: a token that never expires, times that are not numbers, a
/// key under 2048 bits and a critical header.
#[tokio::test]
async fn some_requests_python_accepts_are_refused() {
    let verifier = verifier(&Keys::new([key_set(&[])]));
    assert!(Request::named("valid").accepted_by(&verifier).await);
    let fixture = fixture();
    let cases = fixture["stricter"].as_array().expect("the cases");
    assert_eq!(cases.len(), 7);
    for case in cases {
        assert!(
            !Request::of(case).accepted_by(&verifier).await,
            "{}",
            case["name"]
        );
    }
}

#[tokio::test]
async fn the_authorization_header_matches_in_any_case_and_must_be_there() {
    let verifier = verifier(&Keys::new([key_set(&[])]));
    let mut request = Request::named("valid");
    for name in ["authorization", "AUTHORIZATION"] {
        request.headers[1].0 = name.to_owned();
        assert!(request.accepted_by(&verifier).await, "{name}");
    }
    request.headers[1].0 = "X-Authorization".to_owned();
    assert!(!request.accepted_by(&verifier).await);
}

#[tokio::test]
async fn a_second_authorization_header_is_refused() {
    let verifier = verifier(&Keys::new([key_set(&[])]));
    let mut request = Request::named("valid");
    assert!(request.accepted_by(&verifier).await);
    let token = request.headers[1].1.clone();
    request.headers.push(("authorization".to_owned(), token));
    assert!(!request.accepted_by(&verifier).await);
}

#[tokio::test(start_paused = true)]
async fn webhooks_arriving_together_share_one_fetch() {
    let keys = Keys::delayed([key_set(&["main"])], Duration::from_secs(1));
    let verifier = verifier(&keys);
    let (valid, unknown) = (Request::named("valid"), Request::named("second key"));
    let answers = tokio::join!(
        valid.accepted_by(&verifier),
        unknown.accepted_by(&verifier),
        valid.accepted_by(&verifier),
    );
    assert_eq!(answers, (true, false, true));
    assert_eq!(keys.fetches(), 1);
}

#[tokio::test]
async fn a_bot_without_an_id_accepts_nothing() {
    let request = Request::named("valid");
    let keys = Keys::new([key_set(&[])]);
    assert!(request.accepted_by(&verifier(&keys)).await);
    let nameless = TeamsWebhookVerifier::new("", keys);
    for name in ["valid", "audience empty", "audience missing"] {
        assert!(!Request::named(name).accepted_by(&nameless).await, "{name}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_key_set_is_used_for_300_seconds() {
    assert_eq!(TEAMS_KEYS_LIFETIME, Duration::from_secs(300));
    let keys = Keys::new([key_set(&["main"]), key_set(&["other"])]);
    let verifier = verifier(&keys);
    let request = Request::named("valid");
    assert!(request.accepted_by(&verifier).await);
    tokio::time::advance(TEAMS_KEYS_LIFETIME).await;
    assert!(request.accepted_by(&verifier).await);
    assert_eq!(keys.fetches(), 1);
    // The next set no longer holds the key, so the request it signed is refused.
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(!request.accepted_by(&verifier).await);
    assert_eq!(keys.fetches(), 2);
}

#[tokio::test(start_paused = true)]
async fn an_unknown_key_causes_one_fetch_every_30_seconds() {
    assert_eq!(TEAMS_KEYS_COOLDOWN, Duration::from_secs(30));
    let keys = Keys::new([
        key_set(&["main"]),
        key_set(&["main"]),
        key_set(&["main", "other"]),
    ]);
    let verifier = verifier(&keys);
    let rotated = Request::named("second key");
    assert!(Request::named("valid").accepted_by(&verifier).await);
    tokio::time::advance(TEAMS_KEYS_COOLDOWN - Duration::from_millis(1)).await;
    assert!(!rotated.accepted_by(&verifier).await);
    assert_eq!(keys.fetches(), 1);
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(!rotated.accepted_by(&verifier).await);
    assert!(!rotated.accepted_by(&verifier).await);
    assert_eq!(keys.fetches(), 2);
    tokio::time::advance(TEAMS_KEYS_COOLDOWN).await;
    assert!(rotated.accepted_by(&verifier).await);
    assert_eq!(keys.fetches(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_failed_fetch_refuses_and_the_next_webhook_tries_again() {
    let keys = Keys::new([down(), key_set(&["main"]), down(), key_set(&["main"])]);
    let verifier = verifier(&keys);
    let request = Request::named("valid");
    assert!(!request.accepted_by(&verifier).await);
    assert!(request.accepted_by(&verifier).await);
    // Keys past their lifetime are not used when their replacement cannot be fetched.
    tokio::time::advance(TEAMS_KEYS_LIFETIME + Duration::from_millis(1)).await;
    assert!(!request.accepted_by(&verifier).await);
    assert!(request.accepted_by(&verifier).await);
    assert_eq!(keys.fetches(), 4);
}

#[tokio::test(start_paused = true)]
async fn a_failed_search_for_an_unknown_key_keeps_the_current_set() {
    let keys = Keys::new([key_set(&["main"]), down()]);
    let verifier = verifier(&keys);
    let request = Request::named("valid");
    assert!(request.accepted_by(&verifier).await);
    tokio::time::advance(TEAMS_KEYS_COOLDOWN).await;
    assert!(!Request::named("second key").accepted_by(&verifier).await);
    assert_eq!(keys.fetches(), 2);
    assert!(request.accepted_by(&verifier).await);
    assert_eq!(keys.fetches(), 2);
}

/// Requests naming unknown keys must not queue a fetch each while the platform is down.
#[tokio::test(start_paused = true)]
async fn a_failed_search_for_an_unknown_key_is_not_repeated_for_30_seconds() {
    let keys = Keys::delayed(
        [key_set(&["main"]), down(), key_set(&["main", "other"])],
        Duration::from_secs(1),
    );
    let verifier = verifier(&keys);
    let (valid, unknown) = (Request::named("valid"), Request::named("second key"));
    assert!(valid.accepted_by(&verifier).await);
    tokio::time::advance(TEAMS_KEYS_COOLDOWN).await;
    let searched = tokio::time::Instant::now();
    let answers = tokio::join!(
        unknown.accepted_by(&verifier),
        unknown.accepted_by(&verifier),
        valid.accepted_by(&verifier),
    );
    assert_eq!(answers, (false, false, true));
    assert_eq!(keys.fetches(), 2);
    let left = TEAMS_KEYS_COOLDOWN - searched.elapsed();
    tokio::time::advance(left - Duration::from_millis(1)).await;
    assert!(!unknown.accepted_by(&verifier).await);
    assert_eq!(keys.fetches(), 2);
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(unknown.accepted_by(&verifier).await);
    assert_eq!(keys.fetches(), 3);
}

/// The token's times are read again after the wait for the keys. The token expires at
/// 1766003300.
#[tokio::test(start_paused = true)]
async fn a_token_that_expires_during_the_key_fetch_is_refused() {
    let request = Request::named("valid");
    let almost = SystemTime::UNIX_EPOCH + Duration::from_secs(1_766_003_298);
    for (wait, accepted) in [(1, true), (3, false)] {
        let keys = Keys::delayed([key_set(&["main"])], Duration::from_secs(wait));
        let answer = verifier(&keys)
            .verify(&request.body, &request.headers, almost)
            .await;
        assert_eq!(answer, accepted, "after a fetch of {wait} s");
        assert_eq!(keys.fetches(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn a_fetch_over_5_seconds_is_given_up() {
    assert_eq!(TEAMS_KEYS_TIMEOUT, Duration::from_secs(5));
    let request = Request::named("valid");
    let just_in_time = TEAMS_KEYS_TIMEOUT - Duration::from_millis(1);
    let keys = Keys::delayed([key_set(&["main"])], just_in_time);
    assert!(request.accepted_by(&verifier(&keys)).await);
    let keys = Keys::delayed([key_set(&["main"])], Duration::from_secs(60));
    let started = tokio::time::Instant::now();
    assert!(!request.accepted_by(&verifier(&keys)).await);
    assert_eq!(started.elapsed(), TEAMS_KEYS_TIMEOUT);
}

#[tokio::test]
async fn a_set_without_usable_keys_is_a_failed_fetch() {
    let request = Request::named("valid");
    for set in [
        json!(null),
        json!([]),
        json!("keys"),
        json!({}),
        json!({"keys": null}),
        json!({"keys": {}}),
        json!({"keys": []}),
        json!({"keys": ["main", {"kty": "RSA", "kid": "main"}]}),
        json!({"keys": [{"kty": "EC", "kid": "main", "n": "AQAB", "e": "AQAB"}]}),
    ] {
        let keys = Keys::new([Ok(set.clone()), key_set(&["main"])]);
        let verifier = verifier(&keys);
        assert!(!request.accepted_by(&verifier).await, "{set}");
        assert!(request.accepted_by(&verifier).await, "{set}");
        assert_eq!(keys.fetches(), 2, "{set}");
    }
}

/// Anyone can send these, so they must not make the daemon call the platform.
#[tokio::test]
async fn a_request_no_key_could_save_fetches_nothing() {
    let keys = Keys::new([key_set(&[])]);
    let verifier = verifier(&keys);
    for name in [
        "basic scheme",
        "HS256 header",
        "missing kid",
        "signature not base64",
        "wrong audience",
        "wrong issuer",
        "expired",
        "service differs",
        "body not JSON",
    ] {
        assert!(!Request::named(name).accepted_by(&verifier).await, "{name}");
    }
    assert_eq!(keys.fetches(), 0);
    assert!(Request::named("valid").accepted_by(&verifier).await);
    assert_eq!(keys.fetches(), 1);
}

struct NoSecrets;

impl SecretLookup for NoSecrets {
    fn resolve(&self, _name: &str) -> Option<String> {
        None
    }
}

#[tokio::test]
async fn the_shared_webhook_check_can_run_it() {
    let verifier = Arc::new(verifier(&Keys::new([key_set(&[])])));
    let check = async |name: &str| {
        let request = Request::named(name);
        let verifier = verifier.clone();
        let runtime = tokio::runtime::Handle::current();
        verify_webhook(
            "teams",
            None,
            &NoSecrets,
            Some(&request.body),
            &request.headers,
            WEBHOOK_VERIFICATION_TIMEOUT,
            move |body, headers, _secret| runtime.block_on(verifier.verify(body, headers, now())),
        )
        .await
    };
    assert_eq!(check("valid").await, Ok(()));
    assert_eq!(
        check("expired").await,
        Err(WebhookRefusal::VerificationFailed("teams".to_owned()))
    );
}
