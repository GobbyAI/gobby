//! The signed-request service (rulings R16, R24): single-use nonces and the admission of a seat's
//! signed restart or protected-run request.
//!
//! The oracle is Python's `src/gobby/runtime_grants/signed_request.py` and
//! `AuthService.admit_signed_request` (auth_service.py:495-535). The MACs of the vector are
//! Python's own (tests/runtime_grants/vectors/signed_request_mac.json, written by
//! generate_a1_vectors.py and held to Python by test_a1_vectors.py). The service reads no
//! database, so these tests need none.

use std::future::ready;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use axum::http::{HeaderMap, HeaderValue, Method};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gobby_core::capability_signing_key::{CapabilitySigningKey, read_capability_signing_key};
use gobby_runtime::signed::{
    MAC_HEADER, MacFields, NONCE_HEADER, PAYLOAD_HEADER, SignedRequest, SignedRequests,
    SignedVerdict, request_key, request_mac,
};
use openssl::hash::MessageDigest;
use openssl::pkey::PKey;
use openssl::sign::Signer;
use serde_json::{Value, json};

use super::challenge::{home_with_key, signing_key};

const MAC_VECTOR: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/runtime_grants/vectors/signed_request_mac.json"
));

const NOW: i64 = 1_800_000_000;
const SESSION: &str = "51600000-0000-4000-8000-000000000001";
const RESTART: (Method, &str, &str) = (Method::POST, "/api/admin/restart", "restart");
const PROTECTED_RUNS: (Method, &str, &str) = (
    Method::GET,
    "/api/admin/cron/protected-runs",
    "protected-runs",
);

/// The key as the daemon reads it from a Gobby home.
fn key() -> Result<CapabilitySigningKey> {
    let home = home_with_key(&signing_key()?)?;
    read_capability_signing_key(home.path()).map_err(|error| anyhow!("the key reads: {error:?}"))
}

fn hmac(key: &[u8], message: &[u8]) -> Result<Vec<u8>> {
    let key = PKey::hmac(key)?;
    let mut signer = Signer::new(MessageDigest::sha256(), &key)?;
    signer.update(message)?;
    Ok(signer.sign_to_vec()?)
}

/// A seat's encoded capability payload, expiring at `exp`.
fn payload(session: &str, exp: i64) -> String {
    let claims = json!({
        "agent_run_id": "51600000-0000-4000-8000-000000000002",
        "exp": exp,
        "iat": NOW - 10,
        "kind": "agent_run",
        "machine_id": "51600000-0000-4000-8000-000000000003",
        "project_id": "51600000-0000-4000-8000-000000000004",
        "session_id": session,
    });
    URL_SAFE_NO_PAD.encode(claims.to_string())
}

/// The signature a capability carries over `payload`, which only the seat and the daemon hold.
fn signature(payload: &str) -> Result<Vec<u8>> {
    hmac(
        &signing_key()?,
        format!("gobby-agent-v1.{payload}").as_bytes(),
    )
}

/// One request a seat signed. Each field is public to the test, so a relay can change it.
#[derive(Clone)]
struct Signed {
    method: Method,
    path: String,
    query: String,
    body: Vec<u8>,
    payload: String,
    nonce: String,
    mac: String,
}

impl Signed {
    fn new(route: &(Method, &str, &str), payload: &str, nonce: &str) -> Result<Self> {
        let (method, path, operation) = route;
        let (query, body) = ("wait=1&force=0", b"{\"reason\":\"test\"}".as_slice());
        let mac = request_mac(
            &request_key(&signature(payload)?),
            &MacFields {
                operation,
                method: method.as_str(),
                path,
                query,
                body,
                nonce,
                payload,
            },
        )?;
        Ok(Self {
            method: method.clone(),
            path: (*path).to_owned(),
            query: query.to_owned(),
            body: body.to_vec(),
            payload: payload.to_owned(),
            nonce: nonce.to_owned(),
            mac,
        })
    }

    fn headers(&self) -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            (PAYLOAD_HEADER, &self.payload),
            (NONCE_HEADER, &self.nonce),
            (MAC_HEADER, &self.mac),
        ] {
            headers.insert(name, HeaderValue::from_bytes(value.as_bytes())?);
        }
        Ok(headers)
    }

    async fn sent_with(
        &self,
        store: &SignedRequests,
        headers: &HeaderMap,
        key: Option<&CapabilitySigningKey>,
        live: bool,
    ) -> Result<SignedVerdict> {
        let request = SignedRequest {
            method: &self.method,
            path: &self.path,
            query: Some(&self.query),
            headers,
            body: &self.body,
            now: NOW,
        };
        Ok(store.admit(&request, key, |_| ready(live)).await?)
    }

    /// The verdict for a live seat.
    async fn sent(&self, store: &SignedRequests) -> Result<SignedVerdict> {
        self.sent_with(store, &self.headers()?, Some(&key()?), true)
            .await
    }
}

fn store() -> SignedRequests {
    SignedRequests::new(Instant::now)
}

/// A store whose clock reads the returned number of milliseconds past a fixed start.
fn clocked_store() -> (SignedRequests, Arc<AtomicU64>) {
    let elapsed = Arc::new(AtomicU64::new(0));
    let start = Instant::now();
    let clock = Arc::clone(&elapsed);
    let store =
        SignedRequests::new(move || start + Duration::from_millis(clock.load(Ordering::SeqCst)));
    (store, elapsed)
}

fn issue(store: &SignedRequests, payload: &str) -> Result<String> {
    let nonce = store.issue(payload)?;
    assert!(nonce.is_some(), "a store with room issues a nonce");
    Ok(nonce.unwrap_or_default())
}

fn admitted(verdict: &SignedVerdict) -> bool {
    matches!(verdict, SignedVerdict::Admitted(claims) if claims.session_id == SESSION)
}

#[test]
fn request_mac_matches_pythons_vector() -> Result<()> {
    let document: Value = serde_json::from_str(MAC_VECTOR)?;
    let text = |node: &Value, field: &str| {
        node[field]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("the vector names its {field}"))
    };
    let payload = text(&document, "encoded_payload")?;
    let nonce = text(&document, "nonce")?;
    assert_eq!(text(&document, "signing_key_hex")?, "5a".repeat(32));
    let signature = hmac(&[0x5a; 32], format!("gobby-agent-v1.{payload}").as_bytes())?;
    let cases = document["cases"]
        .as_array()
        .ok_or_else(|| anyhow!("the vector has cases"))?;
    assert_eq!(cases.len(), 6);
    for case in cases {
        let mac = request_mac(
            &request_key(&signature),
            &MacFields {
                operation: &text(case, "operation")?,
                method: &text(case, "method")?,
                path: &text(case, "path")?,
                query: &text(case, "query")?,
                body: text(case, "body")?.as_bytes(),
                nonce: &nonce,
                payload: &payload,
            },
        )?;
        assert_eq!(mac, text(case, "mac")?, "{}", case["name"]);
    }
    Ok(())
}

#[tokio::test]
async fn each_operation_admits_the_seats_own_request() -> Result<()> {
    let store = store();
    let payload = payload(SESSION, NOW + 60);
    for route in [RESTART, PROTECTED_RUNS] {
        let nonce = issue(&store, &payload)?;
        let request = Signed::new(&route, &payload, &nonce)?;
        assert!(admitted(&request.sent(&store).await?), "{}", route.2);
    }
    Ok(())
}

#[tokio::test]
async fn mac_mismatch_leaves_the_nonce_spendable() -> Result<()> {
    let store = store();
    let payload = payload(SESSION, NOW + 60);
    let nonce = issue(&store, &payload)?;
    let request = Signed::new(&RESTART, &payload, &nonce)?;
    let changed = |change: fn(&mut Signed)| {
        let mut request = request.clone();
        change(&mut request);
        request
    };
    for (field, forged) in [
        ("query", changed(|r| r.query = "wait=1&force=1".to_owned())),
        ("body", changed(|r| r.body.push(b' '))),
        ("mac", changed(|r| r.mac = "0".repeat(64))),
        ("short mac", changed(|r| r.mac.truncate(63))),
        ("non-ASCII mac", changed(|r| r.mac = "é".repeat(32))),
        ("upper-case mac", changed(|r| r.mac.make_ascii_uppercase())),
    ] {
        assert_eq!(
            forged.sent(&store).await?,
            SignedVerdict::Rejected,
            "{field}"
        );
    }
    assert!(admitted(&request.sent(&store).await?));
    Ok(())
}

#[tokio::test]
async fn a_mac_for_one_operation_is_refused_on_the_other() -> Result<()> {
    let store = store();
    let payload = payload(SESSION, NOW + 60);
    let nonce = issue(&store, &payload)?;
    let restart = Signed::new(&RESTART, &payload, &nonce)?;
    let mut elsewhere = restart.clone();
    elsewhere.method = PROTECTED_RUNS.0;
    elsewhere.path = PROTECTED_RUNS.1.to_owned();
    assert_eq!(elsewhere.sent(&store).await?, SignedVerdict::Rejected);
    assert!(admitted(&restart.sent(&store).await?));
    Ok(())
}

#[tokio::test]
async fn a_valid_mac_over_another_payloads_nonce_spends_it() -> Result<()> {
    let store = store();
    let owner = payload(SESSION, NOW + 60);
    let other = payload("51600000-0000-4000-8000-000000000009", NOW + 60);
    let nonce = issue(&store, &owner)?;
    let borrowed = Signed::new(&RESTART, &other, &nonce)?;
    assert_eq!(borrowed.sent(&store).await?, SignedVerdict::Rejected);
    let late = Signed::new(&RESTART, &owner, &nonce)?;
    assert_eq!(late.sent(&store).await?, SignedVerdict::Rejected);
    Ok(())
}

/// The verdict for a seat whose liveness reads `live`, and how many times liveness was read.
async fn sent_counting(
    request: &Signed,
    store: &SignedRequests,
    live: bool,
) -> Result<(SignedVerdict, u64)> {
    let reads = AtomicU64::new(0);
    let headers = request.headers()?;
    let signed = SignedRequest {
        method: &request.method,
        path: &request.path,
        query: Some(&request.query),
        headers: &headers,
        body: &request.body,
        now: NOW,
    };
    let verdict = store
        .admit(&signed, Some(&key()?), |_| {
            reads.fetch_add(1, Ordering::SeqCst);
            ready(live)
        })
        .await?;
    Ok((verdict, reads.load(Ordering::SeqCst)))
}

/// Ruling d6443351 (the order of Python's D68 branch): payload verification, the MAC, the nonce
/// spend, then liveness. A bad MAC reads no state and does not learn whether the run is live.
/// Python at 0.9.0 answers run_inactive here (auth_service.py:519-520), a declared difference
/// until D68 lands.
#[tokio::test]
async fn a_bad_mac_on_an_inactive_run_is_rejected_without_a_liveness_read() -> Result<()> {
    let store = store();
    let payload = payload(SESSION, NOW + 60);
    let nonce = issue(&store, &payload)?;
    let request = Signed::new(&RESTART, &payload, &nonce)?;
    let mut forged = request.clone();
    forged.mac = "0".repeat(64);
    assert_eq!(
        sent_counting(&forged, &store, false).await?,
        (SignedVerdict::Rejected, 0)
    );
    assert!(
        admitted(&request.sent(&store).await?),
        "the nonce is unspent"
    );
    Ok(())
}

/// Ruling d6443351: a replayed proof stops at the spent nonce, before liveness.
#[tokio::test]
async fn a_replayed_proof_is_rejected_without_a_liveness_read() -> Result<()> {
    let store = store();
    let payload = payload(SESSION, NOW + 60);
    let nonce = issue(&store, &payload)?;
    let request = Signed::new(&RESTART, &payload, &nonce)?;
    assert!(admitted(&request.sent(&store).await?));
    for live in [true, false] {
        assert_eq!(
            sent_counting(&request, &store, live).await?,
            (SignedVerdict::Rejected, 0),
            "live {live}"
        );
    }
    Ok(())
}

/// Ruling d6443351: a good MAC on an inactive run spends its nonce and then answers
/// run_inactive after one read. Python at 0.9.0 leaves the nonce unspent
/// (auth_service.py:519-534), a declared difference until D68 lands.
#[tokio::test]
async fn a_good_mac_on_an_inactive_run_spends_its_nonce_and_answers_run_inactive() -> Result<()> {
    let store = store();
    let payload = payload(SESSION, NOW + 60);
    let nonce = issue(&store, &payload)?;
    let request = Signed::new(&RESTART, &payload, &nonce)?;
    assert_eq!(
        sent_counting(&request, &store, false).await?,
        (SignedVerdict::RunInactive, 1)
    );
    assert_eq!(
        request.sent(&store).await?,
        SignedVerdict::Rejected,
        "the nonce was spent"
    );
    Ok(())
}

#[tokio::test]
async fn a_replayed_request_is_rejected() -> Result<()> {
    let store = store();
    let payload = payload(SESSION, NOW + 60);
    let nonce = issue(&store, &payload)?;
    let request = Signed::new(&RESTART, &payload, &nonce)?;
    assert!(admitted(&request.sent(&store).await?));
    assert_eq!(request.sent(&store).await?, SignedVerdict::Rejected);
    Ok(())
}

#[test]
fn one_of_several_competing_spends_wins() -> Result<()> {
    const SPENDERS: usize = 8;
    let store = store();
    let payload = payload(SESSION, NOW + 60);
    let nonce = issue(&store, &payload)?;
    let request = Signed::new(&RESTART, &payload, &nonce)?;
    let start = Barrier::new(SPENDERS);
    let verdicts = std::thread::scope(|scope| {
        let spenders: Vec<_> = (0..SPENDERS)
            .map(|_| {
                scope.spawn(|| -> Result<SignedVerdict> {
                    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
                    start.wait();
                    runtime.block_on(request.sent(&store))
                })
            })
            .collect();
        spenders
            .into_iter()
            .map(|spender| spender.join().map_err(|_| anyhow!("a spender panicked"))?)
            .collect::<Result<Vec<_>>>()
    })?;
    assert_eq!(verdicts.iter().filter(|one| admitted(one)).count(), 1);
    let refused = verdicts
        .iter()
        .filter(|one| **one == SignedVerdict::Rejected);
    assert_eq!(refused.count(), SPENDERS - 1);
    Ok(())
}

#[tokio::test]
async fn a_nonce_expires_after_thirty_seconds() -> Result<()> {
    let payload = payload(SESSION, NOW + 60);
    for (elapsed, spendable) in [(29_999, true), (30_000, false)] {
        let (store, clock) = clocked_store();
        let nonce = issue(&store, &payload)?;
        clock.store(elapsed, Ordering::SeqCst);
        let verdict = Signed::new(&RESTART, &payload, &nonce)?
            .sent(&store)
            .await?;
        assert_eq!(admitted(&verdict), spendable, "after {elapsed} ms");
    }
    Ok(())
}

#[tokio::test]
async fn a_full_store_issues_again_when_a_nonce_is_spent_or_expires() -> Result<()> {
    let (store, clock) = clocked_store();
    let payload = payload(SESSION, NOW + 60);
    let first = issue(&store, &payload)?;
    for _ in 1..256 {
        issue(&store, &payload)?;
    }
    assert_eq!(store.issue(&payload)?, None, "the 257th live nonce");
    let spent = Signed::new(&RESTART, &payload, &first)?;
    assert!(admitted(&spent.sent(&store).await?));
    issue(&store, &payload)?;
    assert_eq!(store.issue(&payload)?, None, "the store is full again");
    clock.store(30_000, Ordering::SeqCst);
    issue(&store, &payload)?;
    Ok(())
}

#[tokio::test]
async fn an_incomplete_or_unverifiable_proof_is_rejected_and_keeps_its_nonce() -> Result<()> {
    let store = store();
    let current = payload(SESSION, NOW + 60);
    let nonce = issue(&store, &current)?;
    let request = Signed::new(&RESTART, &current, &nonce)?;
    let key = key()?;
    for name in [PAYLOAD_HEADER, NONCE_HEADER, MAC_HEADER] {
        let mut absent = request.headers()?;
        absent.remove(name);
        let mut empty = request.headers()?;
        empty.insert(name, HeaderValue::from_static(""));
        for headers in [absent, empty] {
            let verdict = request
                .sent_with(&store, &headers, Some(&key), true)
                .await?;
            assert_eq!(verdict, SignedVerdict::Rejected, "{name}");
        }
    }
    let without_key = request
        .sent_with(&store, &request.headers()?, None, true)
        .await?;
    assert_eq!(without_key, SignedVerdict::Rejected, "no signing key");

    let expired = payload(SESSION, NOW);
    let expired_nonce = issue(&store, &expired)?;
    let verdict = Signed::new(&RESTART, &expired, &expired_nonce)?
        .sent(&store)
        .await?;
    assert_eq!(verdict, SignedVerdict::Rejected, "an expired capability");

    let mut elsewhere = request.clone();
    elsewhere.path = "/api/admin/status".to_owned();
    assert_eq!(elsewhere.sent(&store).await?, SignedVerdict::NotSigned);
    assert!(admitted(&request.sent(&store).await?));
    Ok(())
}
