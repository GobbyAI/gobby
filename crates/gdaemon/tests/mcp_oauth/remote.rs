use std::io;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use uuid::Uuid;

pub const NORMAL: u8 = 0;
pub const DENIAL: u8 = 1;
pub const BACKOFF: u8 = 2;
pub const ECHO: u8 = 3;
pub const HOLD_REFRESH: u8 = 4;
pub const MALFORMED: u8 = 5;
pub const PLAIN_ONLY: u8 = 6;
pub const BACKOFF_REGISTRATION: u8 = 7;
pub const HOLD_DISCOVERY: u8 = 8;

pub struct Remote {
    pub fixture: Arc<Fixture>,
    task: JoinHandle<()>,
}

pub struct Fixture {
    origin: Url,
    client_id: String,
    client_secret: String,
    code: String,
    access: String,
    refresh: String,
    rotated_access: String,
    rotated_refresh: String,
    challenge: Mutex<String>,
    verifier: Mutex<String>,
    registered_redirect: Mutex<String>,
    states: Mutex<Vec<String>>,
    redirect: Mutex<Option<Url>>,
    token_endpoint: Mutex<Option<Url>>,
    token_redirect: Mutex<Option<Url>>,
    issuer: Mutex<Option<Url>>,
    mode: AtomicU8,
    pub registration_calls: AtomicUsize,
    pub exchange_calls: AtomicUsize,
    pub token_calls: AtomicUsize,
    pub refresh_calls: AtomicUsize,
    pub resource_calls: AtomicUsize,
    pub rotated_bearer_calls: AtomicUsize,
    pub refresh_arrived: Notify,
    pub release_refresh: Notify,
    pub discovery_arrived: Notify,
    pub release_discovery: Notify,
}

impl Remote {
    pub async fn start() -> io::Result<Self> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let origin = Url::parse(&format!("http://{}", listener.local_addr()?))
            .map_err(|_| io::Error::other("invalid fixture origin"))?;
        let fixture = Arc::new(Fixture {
            origin,
            client_id: Uuid::new_v4().to_string(),
            client_secret: marker(),
            code: marker(),
            access: marker(),
            refresh: marker(),
            rotated_access: marker(),
            rotated_refresh: marker(),
            challenge: Mutex::new(String::new()),
            verifier: Mutex::new(String::new()),
            registered_redirect: Mutex::new(String::new()),
            states: Mutex::new(Vec::new()),
            redirect: Mutex::new(None),
            token_endpoint: Mutex::new(None),
            token_redirect: Mutex::new(None),
            issuer: Mutex::new(None),
            mode: AtomicU8::new(NORMAL),
            registration_calls: AtomicUsize::new(0),
            exchange_calls: AtomicUsize::new(0),
            token_calls: AtomicUsize::new(0),
            refresh_calls: AtomicUsize::new(0),
            resource_calls: AtomicUsize::new(0),
            rotated_bearer_calls: AtomicUsize::new(0),
            refresh_arrived: Notify::new(),
            release_refresh: Notify::new(),
            discovery_arrived: Notify::new(),
            release_discovery: Notify::new(),
        });
        let router = Router::new()
            .route("/mcp", get(resource).post(resource))
            .route("/.well-known/oauth-protected-resource/mcp", get(protected))
            .route("/.well-known/oauth-protected-resource", get(protected))
            .route("/.well-known/oauth-authorization-server", get(metadata))
            .route("/register", post(register))
            .route("/authorize", get(authorize))
            .route("/token", post(token))
            .route("/redirect", get(redirect_resource))
            .with_state(Arc::clone(&fixture));
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("serve the isolated OAuth fixture");
        });
        Ok(Self { fixture, task })
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fixture {
    pub fn url(&self, path: &str) -> Url {
        self.origin.join(path).expect("valid fixture path")
    }

    pub fn mode(&self, mode: u8) {
        self.mode.store(mode, Ordering::SeqCst);
    }

    pub fn redirect_to(&self, destination: Url) {
        *self.redirect.lock().expect("fixture redirect mutex") = Some(destination);
    }

    pub fn advertise_token_endpoint(&self, destination: Url) {
        *self.token_endpoint.lock().expect("fixture endpoint mutex") = Some(destination);
    }

    pub fn redirect_token_to(&self, destination: Url) {
        *self
            .token_redirect
            .lock()
            .expect("fixture token redirect mutex") = Some(destination);
    }

    pub fn advertise_issuer(&self, issuer: Url) {
        *self.issuer.lock().expect("fixture issuer mutex") = Some(issuer);
    }

    pub fn assert_hidden(&self, output: &str) {
        for value in [
            &self.client_secret,
            &self.code,
            &self.access,
            &self.refresh,
            &self.rotated_access,
            &self.rotated_refresh,
        ] {
            let encoded = form_component(value);
            assert!(!output.contains(value), "a raw credential reached output");
            assert!(
                !output.contains(&encoded),
                "an encoded credential reached output"
            );
        }
        let verifier = self.verifier.lock().expect("fixture verifier mutex");
        if !verifier.is_empty() {
            assert!(
                !output.contains(verifier.as_str()),
                "a verifier reached output"
            );
        }
        let raw_basic = STANDARD.encode(format!("{}:{}", self.client_id, self.client_secret));
        for basic in [raw_basic, self.basic_credentials()] {
            assert!(
                !output.contains(&basic),
                "a Basic credential reached output"
            );
        }
    }

    pub fn used_two_distinct_states(&self) -> bool {
        let states = self.states.lock().expect("fixture state mutex");
        states.len() == 2 && states[0] != states[1]
    }

    fn basic_credentials(&self) -> String {
        STANDARD.encode(format!(
            "{}:{}",
            form_component(&self.client_id),
            form_component(&self.client_secret)
        ))
    }

    fn valid_challenge(&self, digest: &str) -> bool {
        self.challenge
            .lock()
            .expect("fixture challenge mutex")
            .as_str()
            == digest
    }

    pub fn is_access(&self, value: &str) -> bool {
        value == self.access
    }

    pub fn is_rotated_access(&self, value: &str) -> bool {
        value == self.rotated_access
    }

    pub fn is_rotated_refresh(&self, value: &str) -> bool {
        value == self.rotated_refresh
    }

    pub fn rotated_token_response(&self) -> Value {
        json!({
            "access_token": self.rotated_access,
            "refresh_token": self.rotated_refresh,
            "token_type": "Bearer",
            "expires_in": 3600,
        })
    }
}

fn marker() -> String {
    format!("{}/+", Uuid::new_v4())
}

fn form_component(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

async fn protected(State(fixture): State<Arc<Fixture>>) -> Json<Value> {
    Json(json!({
        "resource": fixture.url("/mcp").as_str(),
        "authorization_servers": [fixture.origin.as_str().trim_end_matches('/')],
    }))
}

async fn metadata(State(fixture): State<Arc<Fixture>>) -> Json<Value> {
    if fixture.mode.load(Ordering::SeqCst) == HOLD_DISCOVERY {
        fixture.discovery_arrived.notify_one();
        fixture.release_discovery.notified().await;
    }
    let issuer = fixture.issuer.lock().expect("fixture issuer mutex");
    let token_endpoint = fixture
        .token_endpoint
        .lock()
        .expect("fixture endpoint mutex");
    let initial_token_endpoint = fixture.url("/token");
    let method = if fixture.mode.load(Ordering::SeqCst) == PLAIN_ONLY {
        "plain"
    } else {
        "S256"
    };
    Json(json!({
        "issuer": issuer.as_ref().unwrap_or(&fixture.origin).as_str().trim_end_matches('/'),
        "authorization_endpoint": fixture.url("/authorize").as_str(),
        "token_endpoint": token_endpoint.as_ref().unwrap_or(&initial_token_endpoint).as_str(),
        "registration_endpoint": fixture.url("/register").as_str(),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": [method],
        "token_endpoint_auth_methods_supported": ["client_secret_basic"],
        "authorization_response_iss_parameter_supported": true,
    }))
}

async fn register(
    State(fixture): State<Arc<Fixture>>,
    Json(mut registration): Json<Value>,
) -> Response {
    fixture.registration_calls.fetch_add(1, Ordering::SeqCst);
    if fixture.mode.load(Ordering::SeqCst) == BACKOFF_REGISTRATION {
        return (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "17")]).into_response();
    }
    let Some(redirect) = registration["redirect_uris"][0].as_str() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if !Url::parse(redirect).is_ok_and(|value| loopback_callback(&value)) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    *fixture
        .registered_redirect
        .lock()
        .expect("fixture redirect registration mutex") = redirect.to_owned();
    registration["client_id"] = json!(fixture.client_id);
    registration["client_secret"] = json!(fixture.client_secret);
    registration["token_endpoint_auth_method"] = json!("client_secret_basic");
    (StatusCode::CREATED, Json(registration)).into_response()
}

#[derive(Deserialize)]
struct Authorization {
    redirect_uri: String,
    state: String,
    code_challenge: String,
    code_challenge_method: String,
    resource: String,
}

async fn authorize(
    State(fixture): State<Arc<Fixture>>,
    Query(query): Query<Authorization>,
) -> Response {
    if query.code_challenge_method != "S256" || query.resource != fixture.url("/mcp").as_str() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Ok(mut callback) = Url::parse(&query.redirect_uri) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if !loopback_callback(&callback) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if callback.as_str()
        != fixture
            .registered_redirect
            .lock()
            .expect("fixture redirect registration mutex")
            .as_str()
        || !URL_SAFE_NO_PAD
            .decode(&query.state)
            .is_ok_and(|bytes| bytes.len() >= 32)
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    *fixture.challenge.lock().expect("fixture challenge mutex") = query.code_challenge;
    let mut pairs = callback.query_pairs_mut();
    pairs.append_pair("state", &query.state);
    pairs.append_pair("iss", fixture.origin.as_str().trim_end_matches('/'));
    if fixture.mode.load(Ordering::SeqCst) == DENIAL {
        pairs.append_pair("error", "access_denied");
        pairs.append_pair("error_description", &fixture.client_secret);
    } else {
        pairs.append_pair("code", &fixture.code);
    }
    drop(pairs);
    fixture
        .states
        .lock()
        .expect("fixture state mutex")
        .push(query.state);
    (StatusCode::FOUND, [(header::LOCATION, callback.as_str())]).into_response()
}

async fn token(State(fixture): State<Arc<Fixture>>, headers: HeaderMap, body: Bytes) -> Response {
    fixture.token_calls.fetch_add(1, Ordering::SeqCst);
    let redirect = fixture
        .token_redirect
        .lock()
        .expect("fixture token redirect mutex")
        .clone();
    if let Some(destination) = redirect {
        return (
            StatusCode::TEMPORARY_REDIRECT,
            [(header::LOCATION, destination.as_str())],
        )
            .into_response();
    }
    let form: std::collections::BTreeMap<_, _> =
        form_urlencoded::parse(&body).into_owned().collect();
    let field = |key| form.get(key).map(String::as_str).unwrap_or_default();
    let credentials = fixture.basic_credentials();
    if headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        != Some(format!("Basic {credentials}").as_str())
        || field("resource") != fixture.url("/mcp").as_str()
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match field("grant_type") {
        "authorization_code" => {
            fixture.exchange_calls.fetch_add(1, Ordering::SeqCst);
            if field("code") != fixture.code
                || field("code_verifier").len() < 43
                || field("redirect_uri")
                    != fixture
                        .registered_redirect
                        .lock()
                        .expect("fixture redirect registration mutex")
                        .as_str()
            {
                return StatusCode::BAD_REQUEST.into_response();
            }
            *fixture.verifier.lock().expect("fixture verifier mutex") =
                field("code_verifier").into();
            let actual = URL_SAFE_NO_PAD.encode(Sha256::digest(field("code_verifier")));
            if !fixture.valid_challenge(&actual) {
                return StatusCode::BAD_REQUEST.into_response();
            }
            Json(json!({
                "access_token": fixture.access,
                "refresh_token": fixture.refresh,
                "token_type": "Bearer",
                "expires_in": 1,
            }))
            .into_response()
        }
        "refresh_token" => {
            fixture.refresh_calls.fetch_add(1, Ordering::SeqCst);
            if field("refresh_token") != fixture.refresh {
                return StatusCode::BAD_REQUEST.into_response();
            }
            match fixture.mode.load(Ordering::SeqCst) {
                BACKOFF => {
                    (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "17")]).into_response()
                }
                ECHO => (
                    StatusCode::BAD_REQUEST,
                    Json(
                        json!({"error": "invalid_grant", "error_description": format!(
                            "{} {} {} {}", fixture.refresh, fixture.code, credentials,
                            form_component(&fixture.client_secret),
                        )}),
                    ),
                )
                    .into_response(),
                MALFORMED => (
                    StatusCode::OK,
                    format!("invalid-body {}", fixture.rotated_access),
                )
                    .into_response(),
                mode => {
                    if mode == HOLD_REFRESH {
                        fixture.refresh_arrived.notify_one();
                        fixture.release_refresh.notified().await;
                    }
                    Json(fixture.rotated_token_response()).into_response()
                }
            }
        }
        _ => StatusCode::BAD_REQUEST.into_response(),
    }
}

async fn resource(State(fixture): State<Arc<Fixture>>, headers: HeaderMap) -> Response {
    fixture.resource_calls.fetch_add(1, Ordering::SeqCst);
    if headers.get(header::AUTHORIZATION).is_some_and(|value| {
        value.as_bytes() == format!("Bearer {}", fixture.rotated_access).as_bytes()
    }) {
        fixture.rotated_bearer_calls.fetch_add(1, Ordering::SeqCst);
        return StatusCode::NO_CONTENT.into_response();
    }
    if headers
        .get(header::AUTHORIZATION)
        .is_some_and(|value| value.as_bytes() == format!("Bearer {}", fixture.access).as_bytes())
    {
        StatusCode::NO_CONTENT.into_response()
    } else {
        let resource = fixture.url("/.well-known/oauth-protected-resource/mcp");
        (
            StatusCode::UNAUTHORIZED,
            [(
                header::WWW_AUTHENTICATE,
                format!("Bearer resource_metadata=\"{resource}\""),
            )],
        )
            .into_response()
    }
}

async fn redirect_resource(State(fixture): State<Arc<Fixture>>) -> Response {
    let redirect = fixture.redirect.lock().expect("fixture redirect mutex");
    match redirect.as_ref() {
        Some(destination) => (
            StatusCode::TEMPORARY_REDIRECT,
            [(header::LOCATION, destination.as_str())],
        )
            .into_response(),
        None => StatusCode::BAD_REQUEST.into_response(),
    }
}

fn loopback_callback(url: &Url) -> bool {
    url.scheme() == "http" && url.host_str() == Some("127.0.0.1") && url.path() == "/callback"
}

pub fn browser() -> io::Result<Client> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|_| io::Error::other("create fixture browser"))
}

pub async fn returned_callback(browser: &Client, authorization: Url) -> io::Result<Url> {
    let reply = browser
        .get(authorization)
        .send()
        .await
        .map_err(|_| io::Error::other("visit fixture authorization endpoint"))?;
    let location = reply
        .headers()
        .get(header::LOCATION)
        .and_then(|location| location.to_str().ok())
        .and_then(|location| Url::parse(location).ok())
        .filter(loopback_callback)
        .ok_or_else(|| io::Error::other("missing loopback callback"))?;
    Ok(location)
}
