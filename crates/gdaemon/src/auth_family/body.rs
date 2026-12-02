//! The JSON request bodies of login, `POST keys` and `keys/bootstrap`, read under a stated
//! limit and validated into FastAPI's answers.
//!
//! Python states no limit (`src/gobby/servers/routes/auth.py:137-138`,
//! `src/gobby/servers/routes/api_keys.py:120-121`, `:155-158`); the native routes state
//! [`AUTH_JSON_BODY_LIMIT`], axum's default value, and refuse a larger body with axum's own
//! 413. FastAPI reads and decodes the body before any dependency runs, so a read or decode
//! failure answers before any credential check, while a schema failure answers after it.

use axum::body::Body;
use axum::http::HeaderMap;
use axum::response::Response;
use uuid::Uuid;

/// The most bytes an auth JSON body may hold: 2 MiB, axum's default body limit.
pub const AUTH_JSON_BODY_LIMIT: usize = 2 * 1024 * 1024;

/// A body as FastAPI hands it to validation once it is read and decoded.
#[derive(Debug)]
pub struct RequestBody {
    _unread: (),
}

/// Read `body` under [`AUTH_JSON_BODY_LIMIT`] and decode it as FastAPI decodes it for the
/// content type in `headers`.
///
/// # Errors
///
/// The answer to send instead: 413 over the limit, 400 on a failed read, 422 or 400 on a
/// body FastAPI cannot decode.
pub async fn read_request_body(
    headers: &HeaderMap,
    body: Body,
) -> Result<RequestBody, Box<Response>> {
    let _ = (headers, body);
    unimplemented!("auth request bodies are not read yet")
}

impl RequestBody {
    /// Validate this body into `M` as pydantic validates the Python model.
    ///
    /// # Errors
    ///
    /// FastAPI's 422 `{"detail":[...]}` answer listing every failed field.
    pub fn validate<M: RequestModel>(&self) -> Result<M, Box<Response>> {
        unimplemented!("auth request bodies are not validated yet")
    }
}

/// A request model with Python's pydantic fields.
pub trait RequestModel: Sized {}

/// `LoginRequest` (`src/gobby/servers/routes/auth.py:86-91`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginRequest {
    pub email: String,
    pub password: String,
    pub remember_me: bool,
}

/// `MintKeyRequest` (`src/gobby/servers/routes/api_keys.py:63-64`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MintKeyRequest {
    pub label: String,
}

/// `BootstrapKeyRequest` (`src/gobby/servers/routes/api_keys.py:54-60`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootstrapKeyRequest {
    pub email: String,
    pub password: String,
    pub machine_id: Uuid,
    pub hostname: Option<String>,
    pub os: Option<String>,
    pub label: String,
}

impl RequestModel for LoginRequest {}
impl RequestModel for MintKeyRequest {}
impl RequestModel for BootstrapKeyRequest {}
