//! The hub's USER.md: `GET` and `PUT /api/files/user-md`.
//!
//! The document lives in the files owner's `files_home`. A remote-mode daemon is not the
//! owner: it refuses both methods before it reads the request body, and forwards nothing.

use std::future::poll_fn;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use axum::body::{Body, HttpBody};
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use gobby_core::admission::{ADMISSION_UNAVAILABLE, Admission, Refusal, of};
use gobby_core::bootstrap::{DatastoreMode, read_files_home_view_at};
use gobby_core::files_home::{Cancel, Durability, FilesHome, FilesHomeError, Published, RelPath};
use gobby_core::route_family::{Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim};
use serde_json::{Value, json};

use crate::services::ProjectServices;

/// The route both methods answer.
pub const PATH: &str = "/api/files/user-md";
pub(crate) const HUB_PATH: &str = "/api/hub/user";

/// The document's two rows, answered after the refusal gate and the credential check.
pub const CLAIMS: &[RouteClaim] = &[
    claim(Method::GET, PathMatch::Exact(PATH)),
    claim(Method::PUT, PathMatch::Exact(PATH)),
    claim(Method::GET, PathMatch::Exact(HUB_PATH)),
    claim(Method::PUT, PathMatch::Exact(HUB_PATH)),
];

/// The document's name below `files_home`.
const FILE_NAME: &str = "USER.md";
/// The largest document a PUT stores, in UTF-8 bytes.
const CONTENT_LIMIT: usize = 1_048_576;
/// The largest PUT body read: a document at its limit with every byte escaped.
const WIRE_LIMIT: usize = 6_291_470;

/// A row answered after the refusal gate and the credential check.
pub(crate) const fn claim(method: Method, path: PathMatch) -> RouteClaim {
    RouteClaim {
        method: Some(method),
        path,
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

/// Why a request was not served.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// This daemon is not the files owner.
    RemoteTarget,
    /// The status and its `detail` text.
    Detail(StatusCode, String),
    /// A failure whose cause is logged and not sent.
    Internal(String),
}

impl Refused {
    pub(crate) fn detail(status: StatusCode, detail: &str) -> Self {
        Self::Detail(status, detail.to_owned())
    }

    /// `files_home` refused the operation. The body never says why, so the log does;
    /// `missing` is the method's status.
    fn files_home(error: &FilesHomeError, missing: StatusCode) -> Self {
        tracing::warn!(error_class = error.class(), "USER.md refused");
        match error {
            FilesHomeError::Unsupported => {
                Self::Detail(StatusCode::NOT_IMPLEMENTED, error.to_string())
            }
            _ => Self::detail(missing, "files_home is missing"),
        }
    }

    pub(crate) fn into_response(self) -> Response<Body> {
        match self {
            Self::RemoteTarget => reply(
                StatusCode::CONFLICT,
                &json!({"detail": {
                    "error": "remote_target",
                    "message": "this daemon is not the files owner",
                }}),
            ),
            Self::Detail(status, detail) => reply(status, &json!({ "detail": detail })),
            Self::Internal(_) => {
                tracing::error!("files request failed");
                reply(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({
                        "status": "error",
                        "message": "Internal server error",
                        "error_logged": true,
                    }),
                )
            }
        }
    }
}

/// The services an admitted caller reaches, or why it reaches none.
pub(crate) fn admitted<'a>(
    services: Option<&'a ProjectServices>,
    parts: &Parts,
) -> Result<&'a ProjectServices, Refusal> {
    match of(parts) {
        Admission::Admitted(_) => services.ok_or_else(|| {
            Refusal::new(StatusCode::SERVICE_UNAVAILABLE, Some(ADMISSION_UNAVAILABLE))
        }),
        Admission::Unauthenticated => {
            Err(Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")))
        }
        Admission::Rejected(refused) => Err(refused.clone()),
    }
}

/// Answers the claimed request. The caller and the files owner are checked before the body is
/// read, and the whole body is checked before `files_home` is touched.
pub async fn serve(services: Option<&ProjectServices>, request: Request<Body>) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let services = match admitted(services, &parts) {
        Ok(services) => services,
        Err(refusal) => return refusal.into_response(),
    };
    let served = if parts.method == Method::PUT {
        put(services.home(), &parts.headers, body).await
    } else {
        get(services.home()).await
    };
    match served {
        Ok(content) => reply(StatusCode::OK, &json!({ "content": content })),
        Err(refused) => refused.into_response(),
    }
}

async fn get(home: &Path) -> Result<String, Refused> {
    let root = owned_root(home).await?;
    blocking(move || read_document(root.as_deref())).await
}

/// The stored document as a session start seeds it (profile.py:66-77), read as `GET` reads it:
/// an absent document is empty. A daemon that is not the files owner reads nothing and says so.
pub async fn read_user_profile(home: &Path) -> Result<String, String> {
    get(home).await.map_err(|refused| match refused {
        Refused::RemoteTarget => "this daemon is not the files owner".to_owned(),
        Refused::Detail(_, detail) => detail,
        Refused::Internal(cause) => cause,
    })
}

pub(crate) async fn check_put(
    services: &ProjectServices,
    headers: &HeaderMap,
    request: &[u8],
    status: StatusCode,
    response: &[u8],
) -> gobby_core::route_family::ProxiedCheck {
    use gobby_core::route_family::ProxiedCheck;

    if status != StatusCode::OK {
        return ProxiedCheck::Skipped;
    }
    let Ok(request_content) = read_content(
        headers,
        Body::from(axum::body::Bytes::copy_from_slice(request)),
    )
    .await
    else {
        return ProxiedCheck::Mismatch("/status".into());
    };
    if serde_json::from_slice::<Value>(response).ok() != Some(json!({ "content": request_content }))
    {
        return ProxiedCheck::Mismatch("/content".into());
    }
    let Ok(root) = owned_root(services.home()).await else {
        return ProxiedCheck::Skipped;
    };
    match blocking(move || {
        let files = hold(root.as_deref(), StatusCode::NOT_FOUND)?;
        let file = match files.open_read(&document()?) {
            Ok(file) => file,
            Err(FilesHomeError::Io(error)) if error.kind() == ErrorKind::NotFound => {
                return Ok(false);
            }
            Err(error) => return Err(Refused::files_home(&error, StatusCode::NOT_FOUND)),
        };
        if file.len() != request_content.len() as u64 {
            return Ok(false);
        }
        let mut bytes = Vec::with_capacity(request_content.len());
        files
            .read_range(&file, 0..file.len(), &mut bytes)
            .map_err(|error| Refused::Internal(error.to_string()))?;
        Ok(bytes == request_content.as_bytes())
    })
    .await
    {
        Ok(true) => ProxiedCheck::Verified,
        Ok(false) => ProxiedCheck::Mismatch("stored document differs".into()),
        Err(_) => ProxiedCheck::Skipped,
    }
}

async fn put(home: &Path, headers: &HeaderMap, body: Body) -> Result<String, Refused> {
    let root = owned_root(home).await?;
    let content = read_content(headers, body).await?;
    blocking(move || {
        write_document(root.as_deref(), &content)?;
        Ok(content)
    })
    .await
}

/// The configured `files_home`, or `None` when the owner has none configured. The bootstrap is
/// read for each request.
pub(crate) async fn owned_root(home: &Path) -> Result<Option<PathBuf>, Refused> {
    if home.as_os_str().is_empty() {
        return Err(Refused::Internal("the daemon home is unconfigured".into()));
    }
    let bootstrap = home.join("bootstrap.yaml");
    blocking(move || {
        // The error may quote the file, which holds credentials.
        let view = read_files_home_view_at(&bootstrap)
            .map_err(|_| Refused::Internal("bootstrap.yaml names no files owner".into()))?;
        match view.datastore_mode {
            DatastoreMode::Remote => Err(Refused::RemoteTarget),
            DatastoreMode::Local => Ok(view.files_home),
        }
    })
    .await
}

pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Refused> + Send + 'static,
) -> Result<T, Refused> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|error| Err(Refused::Internal(error.to_string())))
}

fn hold(root: Option<&Path>, missing: StatusCode) -> Result<FilesHome, Refused> {
    let root = root.ok_or_else(|| {
        tracing::warn!("USER.md refused: files_home is not configured");
        Refused::detail(missing, "files_home is missing")
    })?;
    FilesHome::hold(root).map_err(|error| Refused::files_home(&error, missing))
}

fn document() -> Result<RelPath, Refused> {
    RelPath::new(FILE_NAME).map_err(|error| Refused::Internal(error.to_string()))
}

/// The stored document as Python reads text: UTF-8, universal newlines, stripped. An absent
/// document is empty. One that is not a regular file with a single link is refused unread.
fn read_document(root: Option<&Path>) -> Result<String, Refused> {
    let missing = StatusCode::NOT_FOUND;
    let files = hold(root, missing)?;
    let file = match files.open_read(&document()?) {
        Ok(file) => file,
        Err(FilesHomeError::Io(error)) if error.kind() == ErrorKind::NotFound => {
            return Ok(String::new());
        }
        Err(error @ FilesHomeError::IdentityChanged) => {
            return Err(Refused::files_home(&error, missing));
        }
        Err(error) => return Err(Refused::Internal(error.to_string())),
    };
    let mut bytes = Vec::new();
    files
        .read_range(&file, 0..file.len(), &mut bytes)
        .map_err(|error| Refused::Internal(error.to_string()))?;
    let text = String::from_utf8(bytes)
        .map_err(|error| Refused::Internal(error.utf8_error().to_string()))?;
    Ok(text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        // Python's whitespace is Rust's plus the four ASCII separators.
        .trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
        .to_owned())
}

fn write_document(root: Option<&Path>, content: &str) -> Result<(), Refused> {
    let files = hold(root, StatusCode::CONFLICT)?;
    published(files.write_stream(
        &document()?,
        content.as_bytes(),
        CONTENT_LIMIT as u64,
        &Cancel::new(),
    ))
}

/// What a write's outcome answers. A failure before publication left the stored bytes as they
/// were and is a conflict; one after it left the new bytes in an uncertain state.
fn published(outcome: Result<Published, FilesHomeError>) -> Result<(), Refused> {
    match outcome {
        Ok(Published {
            durability: Durability::Complete,
            ..
        }) => Ok(()),
        Ok(Published {
            durability: Durability::Uncertain,
            ..
        }) => Err(Refused::Internal(
            "USER.md was replaced but its directory was not synced".into(),
        )),
        // Both follow the rename. `Replaced` carries no durability, so it confirms nothing.
        Err(error @ (FilesHomeError::Replaced | FilesHomeError::Moved { .. })) => {
            Err(Refused::Internal(error.to_string()))
        }
        Err(error) => Err(Refused::files_home(&error, StatusCode::CONFLICT)),
    }
}

/// The document a PUT body carries, within both limits.
async fn read_content(headers: &HeaderMap, body: Body) -> Result<String, Refused> {
    let raw = read_body(headers, body).await?;
    let payload: Value = serde_json::from_slice(&raw)
        .map_err(|_| Refused::detail(StatusCode::BAD_REQUEST, "USER.md body must be JSON"))?;
    let content = match payload {
        Value::Object(mut fields) => fields.remove("content"),
        _ => None,
    };
    let Some(Value::String(content)) = content else {
        return Err(Refused::detail(
            StatusCode::BAD_REQUEST,
            "body must be {content: string}",
        ));
    };
    if content.len() > CONTENT_LIMIT {
        return Err(Refused::detail(
            StatusCode::PAYLOAD_TOO_LARGE,
            "USER.md content exceeds decoded limit",
        ));
    }
    Ok(content)
}

/// The body's bytes. A declared length past the limit is refused before the body is read, and
/// an undeclared one as soon as it passes the limit.
async fn read_body(headers: &HeaderMap, mut body: Body) -> Result<Vec<u8>, Refused> {
    let over_limit = || {
        Refused::detail(
            StatusCode::PAYLOAD_TOO_LARGE,
            "USER.md body exceeds wire limit",
        )
    };
    if let Some(declared) = headers.get(CONTENT_LENGTH) {
        let length: u64 = declared
            .to_str()
            .ok()
            .and_then(|text| text.parse().ok())
            .ok_or_else(|| Refused::detail(StatusCode::BAD_REQUEST, "invalid Content-Length"))?;
        if length > WIRE_LIMIT as u64 {
            return Err(over_limit());
        }
    }
    let mut raw = Vec::new();
    while let Some(frame) = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
        let frame = frame
            .map_err(|_| Refused::detail(StatusCode::BAD_REQUEST, "USER.md body was not read"))?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        if data.len() > WIRE_LIMIT - raw.len() {
            return Err(over_limit());
        }
        raw.extend_from_slice(&data);
    }
    Ok(raw)
}

pub(crate) fn reply(status: StatusCode, body: &Value) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(windows))]
    use gobby_core::files_home::Identity;

    /// A write that failed before publication is a conflict, and one that published with an
    /// uncertain result is an internal error. Python answers 500 to a failed staging write.
    #[test]
    fn write_outcomes_separate_unpublished_from_uncertain() {
        #[cfg(not(windows))]
        let identity = Identity { dev: 1, ino: 2 };
        #[cfg(windows)]
        let identity = {
            use gobby_core::files_home::ReadOnlyFilesHome;

            let dir = tempfile::tempdir().expect("create a temporary files home");
            ReadOnlyFilesHome::hold(dir.path())
                .expect("hold the temporary files home")
                .root_identity()
                .expect("read the temporary files home identity")
        };
        let stored = |durability| {
            published(Ok(Published {
                identity,
                durability,
            }))
        };
        assert_eq!(stored(Durability::Complete), Ok(()));
        assert!(matches!(
            stored(Durability::Uncertain),
            Err(Refused::Internal(_))
        ));
        assert!(matches!(
            published(Err(FilesHomeError::Moved {
                durability: Durability::Complete
            })),
            Err(Refused::Internal(_))
        ));
        assert!(matches!(
            published(Err(FilesHomeError::Replaced)),
            Err(Refused::Internal(_))
        ));
        for unpublished in [
            FilesHomeError::Io(ErrorKind::StorageFull.into()),
            FilesHomeError::IdentityChanged,
        ] {
            assert_eq!(
                published(Err(unpublished)),
                Err(Refused::detail(
                    StatusCode::CONFLICT,
                    "files_home is missing"
                ))
            );
        }
    }
}
