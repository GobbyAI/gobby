//! Shared HTTP and output boundary for dormant operator verbs.

use std::borrow::Cow;
use std::path::Path;
use std::time::Duration;

use gobby_core::json::{indent::dumps2, Json};
use gobby_core::project::{find_project_root, read_project_id};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, Url};
use serde_json::Value;
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};
use uuid::Uuid;

use super::{
    daemon_probe::{LocalListenerError, LocalOperatorListener},
    CommandError,
};

pub mod probe;
#[path = "projects.rs"]
pub mod projects;
#[path = "tasks.rs"]
pub mod tasks;

/// Read the canonical ID from the nearest project marker, matching Python's cwd lookup.
pub(super) fn project_json_id(cwd: &Path) -> Option<String> {
    let resolved = cwd.canonicalize().ok();
    let start = resolved.as_deref().unwrap_or(cwd);
    let marker = start
        .ancestors()
        .map(|directory| directory.join(".gobby").join("project.json"))
        .find(|marker| marker.exists())?;
    let marker: Value = serde_json::from_slice(&std::fs::read(marker).ok()?).ok()?;
    let id = Uuid::parse_str(marker.get("id")?.as_str()?).ok()?;
    Some(id.to_string())
}

#[cfg(test)]
#[path = "../../tests/support/cli_golden.rs"]
pub(crate) mod cli_golden;

#[cfg(test)]
#[path = "../../tests/projects_verb.rs"]
mod projects_tests;

#[cfg(test)]
#[path = "../../tests/tasks_verb.rs"]
mod tests;

const DEADLINE: Duration = Duration::from_secs(5);
const PROJECT_HEADER: &str = "x-gobby-project-id";
const CLI_INTERNAL_HEADER: &str = "x-gobby-cli-internal";
/// An error body longer than this is dropped.
const MAX_ERROR_BODY: usize = 16 * 1024;

/// A 502 or 503 can quote backend output, so its body is never read.
fn is_gateway_failure(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE
    )
}

/// Describe a failed reply by its status alone.
pub(super) fn status_error(status: StatusCode) -> String {
    let code = status.as_u16();
    if is_gateway_failure(status) {
        format!("daemon backend unavailable (HTTP {code})")
    } else {
        format!("daemon returned HTTP {code}")
    }
}

/// Escape control and format characters in an untrusted single-line value.
pub(crate) fn escape_terminal_text(text: &str) -> Cow<'_, str> {
    escape_terminal(text, is_terminal_control)
}

/// Escape controls in an untrusted text block while preserving its line breaks.
pub(crate) fn escape_terminal_multiline(text: &str) -> Cow<'_, str> {
    escape_terminal(text, |character| {
        character != '\n' && is_terminal_control(character)
    })
}

fn is_terminal_control(character: char) -> bool {
    character.is_control()
        || matches!(character, '\u{2028}' | '\u{2029}')
        || character.general_category() == GeneralCategory::Format
}

fn escape_terminal(text: &str, should_escape: impl Fn(char) -> bool) -> Cow<'_, str> {
    let Some(first) = text.find(&should_escape) else {
        return Cow::Borrowed(text);
    };
    let (prefix, tail) = text.split_at(first);
    let mut output = String::with_capacity(text.len());
    output.push_str(prefix);
    for character in tail.chars() {
        if should_escape(character) {
            match character {
                '\n' => output.push_str(r"\n"),
                '\r' => output.push_str(r"\r"),
                '\t' => output.push_str(r"\t"),
                _ => output.extend(character.escape_unicode()),
            }
        } else {
            output.push(character);
        }
    }
    Cow::Owned(output)
}

pub struct OperatorClient {
    http: Client,
    base_url: Url,
    authorization: Option<HeaderValue>,
    local_listener: Option<LocalOperatorListener>,
}

/// A completed HTTP exchange. Callers can handle selected statuses before using the fallback.
pub struct OperatorReply {
    pub status: StatusCode,
    /// `None` when the body is not JSON or was dropped.
    pub body: Option<Value>,
    /// The body as sent, or empty when it was dropped. Escape it before printing.
    pub text: String,
}

/// A fetched response: success stays unread, anything else is read and bounded.
pub(crate) enum Fetched {
    Streaming(Response),
    Refused(OperatorReply),
}

fn unanswered(error: &reqwest::Error) -> CommandError {
    CommandError::connection(if error.is_timeout() {
        "daemon request timed out"
    } else {
        "daemon request failed"
    })
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct OperatorOutput {
    pub exit: i32,
    pub stdout: String,
    pub stderr: String,
}

impl OperatorClient {
    pub(super) fn has_credential(&self) -> bool {
        self.authorization.is_some()
    }

    pub fn new(base_url: &str, token: Option<&str>) -> Result<Self, CommandError> {
        Self::with_credential(Self::parse_daemon_url(base_url)?, token, None)
    }

    pub(super) fn for_local_listener(
        base_url: &str,
        gobby_home: &Path,
        bootstrap_path: &Path,
    ) -> Result<Self, CommandError> {
        Self::with_local_listener(
            Self::parse_daemon_url(base_url)?,
            gobby_home,
            bootstrap_path,
        )
    }

    pub(super) fn for_operator_context(
        base_url: &str,
        gobby_home: &Path,
        bootstrap_path: &Path,
    ) -> Result<Self, CommandError> {
        let base_url = Self::parse_daemon_url(base_url)?;
        if LocalOperatorListener::local_listener_ip(&base_url).is_some() {
            return Self::with_local_listener(base_url, gobby_home, bootstrap_path);
        }
        if base_url.scheme() != "https" {
            return Err(CommandError::connection(
                "Remote Gobby daemon URLs must use HTTPS",
            ));
        }
        let token = gobby_core::local_token::read_api_key_for_bootstrap(bootstrap_path).ok();
        Self::with_credential(base_url, token.as_deref().map(str::trim), None)
    }

    fn with_local_listener(
        mut base_url: Url,
        gobby_home: &Path,
        bootstrap_path: &Path,
    ) -> Result<Self, CommandError> {
        let address = LocalOperatorListener::loopback_address(&mut base_url)?;
        let local_listener = LocalOperatorListener {
            address,
            pid_file: gobby_home.join("gobby.pid"),
        };
        let token = gobby_core::local_token::read_api_key_for_bootstrap(bootstrap_path).ok();
        Self::with_credential(
            base_url,
            token.as_deref().map(str::trim),
            Some(local_listener),
        )
    }

    fn with_credential(
        base_url: Url,
        token: Option<&str>,
        local_listener: Option<LocalOperatorListener>,
    ) -> Result<Self, CommandError> {
        let authorization = token
            .map(|token| {
                if token.trim().is_empty() {
                    return Err(CommandError::connection("daemon credential is empty"));
                }
                let mut header = HeaderValue::from_str(&format!("Bearer {token}"))
                    .map_err(|_| CommandError::connection("daemon credential is invalid"))?;
                header.set_sensitive(true);
                Ok(header)
            })
            .transpose()?;
        let mut http = Self::http_builder();
        if local_listener.is_some() {
            http = http.retry(reqwest::retry::never());
        }
        let http = http
            .build()
            .map_err(|_| CommandError::connection("could not start daemon HTTP client"))?;
        Ok(Self {
            http,
            base_url,
            authorization,
            local_listener,
        })
    }

    pub(super) fn for_browser_sign_in(
        base_url: &str,
        bootstrap_path: &Path,
    ) -> Result<Self, CommandError> {
        let base_url = Self::parse_daemon_url(base_url)?;
        if !base_url
            .host_str()
            .is_some_and(gobby_core::bootstrap::is_loopback_host)
        {
            return Err(CommandError::connection(
                "sign-in requires a loopback daemon",
            ));
        }
        let credentials = gobby_core::local_token::read_daemon_auth_headers(bootstrap_path)
            .map_err(|_| CommandError::connection("daemon authentication unavailable"))?;
        let mut headers = HeaderMap::new();
        for (name, value) in credentials {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| CommandError::connection("invalid daemon authentication header"))?;
            let mut value = HeaderValue::from_str(&value)
                .map_err(|_| CommandError::connection("invalid daemon authentication header"))?;
            value.set_sensitive(true);
            headers.insert(name, value);
        }
        let http = Self::http_builder()
            .default_headers(headers)
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| CommandError::connection("could not start daemon HTTP client"))?;
        Ok(Self {
            http,
            base_url,
            authorization: None,
            local_listener: None,
        })
    }

    fn parse_daemon_url(base_url: &str) -> Result<Url, CommandError> {
        let base_url =
            Url::parse(base_url).map_err(|_| CommandError::connection("invalid daemon address"))?;
        if !matches!(base_url.scheme(), "http" | "https")
            || base_url.host().is_none()
            || !base_url.username().is_empty()
            || base_url.password().is_some()
            || base_url.query().is_some()
            || base_url.fragment().is_some()
        {
            return Err(CommandError::connection("invalid daemon address"));
        }
        Ok(base_url)
    }

    fn http_builder() -> reqwest::ClientBuilder {
        Client::builder()
            .connect_timeout(DEADLINE)
            .timeout(DEADLINE)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
    }

    pub async fn request(
        &self,
        method: Method,
        path: &[&str],
        query: &[(&str, &str)],
        project: Option<&str>,
        body: Option<&Value>,
    ) -> Result<OperatorReply, CommandError> {
        self.request_with_deadline(method, path, query, project, body, DEADLINE)
            .await
    }

    pub(super) async fn checked_shutdown(
        &self,
        identity: HeaderValue,
        force: bool,
        terminals: bool,
        restart: bool,
    ) -> Result<OperatorReply, CommandError> {
        self.verify_local_listener().await?;
        let mut query = vec![
            ("force", if force { "true" } else { "false" }),
            ("terminals", if terminals { "true" } else { "false" }),
        ];
        if restart {
            query.push(("restart_supervisor", "true"));
        }
        let response = self
            .request_builder(
                Method::POST,
                &["api", "admin", "shutdown", "checked"],
                &query,
                None,
                None,
                DEADLINE,
            )?
            .header("x-gobby-stop-identity", identity)
            .send()
            .await
            .map_err(|error| unanswered(&error))?;
        let status = response.status();
        let bytes = if status.is_server_error() {
            Vec::new()
        } else {
            Self::read_body(response, MAX_ERROR_BODY).await?
        };
        Ok(OperatorReply {
            status,
            body: serde_json::from_slice(&bytes).ok(),
            text: String::from_utf8_lossy(&bytes).into_owned(),
        })
    }

    /// Ask the daemon to restart itself.
    pub(super) async fn restart(
        &self,
        force: bool,
        terminals: bool,
        deadline: Duration,
    ) -> Result<OperatorReply, CommandError> {
        let query = [
            ("force", if force { "true" } else { "false" }),
            ("terminals", if terminals { "true" } else { "false" }),
        ];
        let path = ["api", "admin", "restart"];
        let response = self
            .send(Method::POST, &path, &query, None, None, deadline)
            .await?;
        Self::bounded_reply(response).await
    }

    /// Read a bounded body for any status. A 503 on restart names a running shutdown there.
    pub(super) async fn bounded_reply(response: Response) -> Result<OperatorReply, CommandError> {
        let status = response.status();
        let bytes = Self::read_body(response, MAX_ERROR_BODY).await?;
        Ok(OperatorReply {
            status,
            body: serde_json::from_slice(&bytes).ok(),
            text: String::from_utf8_lossy(&bytes).into_owned(),
        })
    }

    /// Set the total timeout for one request, including its response body.
    pub(crate) async fn request_with_deadline(
        &self,
        method: Method,
        path: &[&str],
        query: &[(&str, &str)],
        project: Option<&str>,
        body: Option<&Value>,
        deadline: Duration,
    ) -> Result<OperatorReply, CommandError> {
        let response = self
            .send(method, path, query, project, body, deadline)
            .await?;
        Self::read_reply(response).await
    }

    /// Read gateway error details within the same body limit as other HTTP errors.
    pub(super) async fn request_bounded(
        &self,
        method: Method,
        path: &[&str],
        body: Option<&Value>,
        deadline: Duration,
    ) -> Result<OperatorReply, CommandError> {
        let response = self.send(method, path, &[], None, body, deadline).await?;
        let status = response.status();
        let http_error = status.as_u16() >= 400;
        let limit = if http_error {
            MAX_ERROR_BODY
        } else {
            usize::MAX
        };
        let bytes = Self::read_body_up_to(response, limit)
            .await?
            .ok_or_else(|| {
                CommandError::connection("daemon response exceeds the error body limit")
            })?;
        let mut body = serde_json::from_slice(&bytes).ok();
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        if let Some(token) = self
            .authorization
            .as_ref()
            .filter(|_| http_error)
            .and_then(|value| std::str::from_utf8(value.as_bytes()).ok())
            .and_then(|value| value.strip_prefix("Bearer "))
        {
            body = body.map(|value| redact_response_json(value, token));
            text = text.replace(token, "[REDACTED]");
        }
        Ok(OperatorReply { status, body, text })
    }

    /// Send one request and hand back a successful response unread, so its body can stream.
    /// Any other status is read like `request`.
    pub(crate) async fn fetch(
        &self,
        method: Method,
        path: &[&str],
        query: &[(&str, &str)],
        deadline: Duration,
    ) -> Result<Fetched, CommandError> {
        let response = self.send(method, path, query, None, None, deadline).await?;
        if response.status().is_success() {
            return Ok(Fetched::Streaming(response));
        }
        Self::read_reply(response).await.map(Fetched::Refused)
    }

    pub(super) async fn send(
        &self,
        method: Method,
        path: &[&str],
        query: &[(&str, &str)],
        project: Option<&str>,
        body: Option<&Value>,
        deadline: Duration,
    ) -> Result<Response, CommandError> {
        self.verify_local_listener().await?;
        self.request_builder(method, path, query, project, body, deadline)?
            .send()
            .await
            .map_err(|error| unanswered(&error))
    }

    async fn verify_local_listener(&self) -> Result<(), LocalListenerError> {
        if let Some(listener) = &self.local_listener {
            listener.verify().await?;
        }
        Ok(())
    }

    fn request_builder(
        &self,
        method: Method,
        path: &[&str],
        query: &[(&str, &str)],
        project: Option<&str>,
        body: Option<&Value>,
        deadline: Duration,
    ) -> Result<RequestBuilder, CommandError> {
        // URL parsing can normalize dot segments and discard tabs and newlines.
        if path
            .iter()
            .any(|segment| matches!(*segment, "." | "..") || segment.contains(['\t', '\r', '\n']))
        {
            return Err(CommandError::usage("invalid daemon path segment"));
        }
        let mut url = self.base_url.clone();
        url.path_segments_mut()
            .map_err(|_| CommandError::connection("invalid daemon address"))?
            .pop_if_empty()
            .extend(path);
        let mut request = self.http.request(method, url).timeout(deadline);
        if let Some(authorization) = &self.authorization {
            request = request.header(AUTHORIZATION, authorization.clone());
        }
        if path.starts_with(&["api", "mcp"]) {
            request = request.header(CLI_INTERNAL_HEADER, "1");
        }
        if !query.is_empty() {
            request = request.query(query);
        }
        if let Some(project) = project {
            let id =
                Uuid::parse_str(project).map_err(|_| CommandError::usage("invalid project ID"))?;
            request = request.header(PROJECT_HEADER, id.to_string());
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        Ok(request)
    }

    /// The body, or nothing when it is longer than `success_limit` for a success and
    /// [`MAX_ERROR_BODY`] for another status.
    async fn read_body(response: Response, success_limit: usize) -> Result<Vec<u8>, CommandError> {
        let limit = if response.status().is_success() {
            success_limit
        } else {
            MAX_ERROR_BODY
        };
        Ok(Self::read_body_up_to(response, limit)
            .await?
            .unwrap_or_default())
    }

    async fn read_body_up_to(
        mut response: Response,
        limit: usize,
    ) -> Result<Option<Vec<u8>>, CommandError> {
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| CommandError::connection("could not read daemon response"))?
        {
            if chunk.len() > limit - bytes.len() {
                return Ok(None);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(Some(bytes))
    }

    pub(super) async fn read_reply(response: Response) -> Result<OperatorReply, CommandError> {
        let status = response.status();
        let bytes = if is_gateway_failure(status) {
            Vec::new()
        } else {
            Self::read_body(response, usize::MAX).await?
        };
        let body = serde_json::from_slice(&bytes).ok();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        Ok(OperatorReply { status, body, text })
    }

    /// Resolve an explicit UUID or name, or the project marker above the working directory.
    pub async fn resolve_project(
        &self,
        cwd: &Path,
        explicit: Option<&str>,
    ) -> Result<Option<String>, CommandError> {
        if let Some(project) = explicit {
            if let Ok(id) = Uuid::parse_str(project) {
                return Ok(Some(id.to_string()));
            }
            let response = self
                .request(Method::GET, &["api", "projects"], &[], None, None)
                .await?
                .into_json()?;
            let rows = response
                .as_array()
                .ok_or_else(|| CommandError::connection("invalid project listing"))?;
            let mut matches = rows.iter().filter(|row| row["name"] == project);
            let shown = escape_terminal_text(project);
            let row = matches
                .next()
                .ok_or_else(|| CommandError::usage(format!("unknown project: {shown}")))?;
            if matches.next().is_some() {
                return Err(CommandError::usage(format!("ambiguous project: {shown}")));
            }
            let id = row["id"]
                .as_str()
                .and_then(|text| Uuid::parse_str(text).ok())
                .ok_or_else(|| CommandError::connection("invalid project ID in daemon response"))?;
            return Ok(Some(id.to_string()));
        }

        find_project_root(cwd)
            .map(|root| {
                let id = read_project_id(&root)
                    .map_err(|_| CommandError::usage("could not read the local project ID"))?;
                Uuid::parse_str(&id)
                    .map(|id| id.to_string())
                    .map_err(|_| CommandError::usage("invalid local project ID"))
            })
            .transpose()
    }
}

fn redact_response_json(value: Value, token: &str) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace(token, "[REDACTED]")),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| redact_response_json(item, token))
                .collect(),
        ),
        Value::Object(entries) => Value::Object(
            entries
                .into_iter()
                .map(|(key, item)| {
                    (
                        key.replace(token, "[REDACTED]"),
                        redact_response_json(item, token),
                    )
                })
                .collect(),
        ),
        other => other,
    }
}

impl OperatorReply {
    pub fn into_json(self) -> Result<Value, CommandError> {
        if is_gateway_failure(self.status) {
            return Err(CommandError {
                code: 1,
                message: status_error(self.status),
            });
        }
        let refusal = if self.status == StatusCode::UNAUTHORIZED {
            3
        } else {
            1
        };
        let body = self.body.ok_or_else(|| CommandError {
            // A refusal whose body is empty or was dropped as oversized exits as a refusal.
            code: if self.text.is_empty() && !self.status.is_success() {
                refusal
            } else {
                3
            },
            message: format!("daemon returned non-JSON HTTP {}", self.status.as_u16()),
        })?;
        if self.status.is_success() {
            return Ok(body);
        }
        let error = body.get("detail").unwrap_or(&body);
        let code = error.get("code").and_then(Value::as_str);
        let message = error
            .get("message")
            .or_else(|| error.get("error"))
            .and_then(Value::as_str)
            .or_else(|| error.as_str());
        let message = match (code, message) {
            (Some(code), Some(message)) => format!("{code}: {message}"),
            (Some(text), None) | (None, Some(text)) => text.to_owned(),
            (None, None) => status_error(self.status),
        };
        Err(CommandError {
            code: refusal,
            message: escape_terminal_text(&message).into_owned(),
        })
    }
}

impl OperatorOutput {
    pub fn json(value: &Value) -> Result<Self, CommandError> {
        let mut stdout = dumps2(&Json::from(value));
        stdout.push('\n');
        Ok(Self {
            stdout,
            ..Self::default()
        })
    }

    pub fn from_error(error: CommandError) -> Self {
        Self {
            exit: error.code,
            stderr: format!("{}\n", error.message),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod listener_tests {
    use super::{HeaderValue, OperatorClient};
    use crate::mock_daemon::MockDaemon;

    #[test]
    fn default_operator_client_requires_https_for_remote_destinations() {
        let home = tempfile::tempdir().expect("temporary home");
        std::fs::write(
            home.path().join("bootstrap.yaml"),
            "api_key: fixture-token\n",
        )
        .expect("fake bootstrap token");

        let bootstrap = home.path().join("bootstrap.yaml");
        let secure = OperatorClient::for_operator_context(
            "https://192.0.2.10:8765",
            home.path(),
            &bootstrap,
        )
        .expect("accept a remote HTTPS daemon URL");
        assert!(secure.has_credential());

        let result =
            OperatorClient::for_operator_context("http://192.0.2.10:8765", home.path(), &bootstrap);
        assert!(result.is_err_and(|error| error.message.contains("HTTPS")));
    }

    #[tokio::test]
    async fn checked_shutdown_refuses_an_unclaimed_listener() {
        let home = tempfile::tempdir().expect("temporary home");
        let daemon = MockDaemon::start("fixture-token").await;
        std::fs::write(
            home.path().join("bootstrap.yaml"),
            "api_key: fixture-token\n",
        )
        .expect("fake bootstrap token");
        let client = OperatorClient::for_operator_context(
            daemon.url(),
            home.path(),
            &home.path().join("bootstrap.yaml"),
        )
        .expect("valid local daemon URL");
        daemon.enqueue(
            "POST",
            "/api/admin/shutdown/checked?force=false&terminals=false",
            200,
            serde_json::json!({"status": "shutting_down"}),
        );

        let result = client
            .checked_shutdown(
                HeaderValue::from_static("fixture-identity"),
                false,
                false,
                false,
            )
            .await;
        assert!(result.is_err_and(|error| error
            .message
            .contains("Cannot verify the local Gobby daemon listener")));
        assert_eq!(daemon.http_request_count(), 0);
    }
}

#[cfg(test)]
mod cli_internal_tests {
    use super::{Method, OperatorClient, CLI_INTERNAL_HEADER};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    #[tokio::test]
    async fn operator_marks_only_mcp_requests_on_the_wire() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("loopback");
        let address = listener.local_addr().expect("local address");
        let routes: [(Method, &[&str]); 4] = [
            (Method::POST, &["api", "mcp", "fixture", "tools", "read"]),
            (Method::POST, &["api", "mcp", "tools", "call"]),
            (Method::GET, &["api", "mcp", "tools"]),
            (Method::POST, &["api", "mcp-settings"]),
        ];
        let request_count = routes.len();
        let wire = tokio::spawn(async move {
            let mut markers = Vec::with_capacity(request_count);
            for _ in 0..request_count {
                let (stream, _) = listener.accept().await.expect("fake request");
                let mut stream = BufReader::new(stream);
                let mut marker = None;
                let mut line = String::new();
                while stream.read_line(&mut line).await.expect("read header") > 0 && line != "\r\n"
                {
                    if let Some((_, value)) = line
                        .split_once(':')
                        .filter(|(name, _)| name.eq_ignore_ascii_case(CLI_INTERNAL_HEADER))
                    {
                        marker = Some(value.trim().to_owned());
                    }
                    line.clear();
                }
                stream
                    .into_inner()
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    )
                    .await
                    .expect("fake reply");
                markers.push(marker);
            }
            markers
        });
        let client =
            OperatorClient::new(&format!("http://{address}"), None).expect("operator client");
        for (method, path) in routes {
            client
                .request(method, path, &[], None, None)
                .await
                .expect("loopback response");
        }
        assert_eq!(
            wire.await.expect("captured headers"),
            [Some("1".into()), Some("1".into()), Some("1".into()), None]
        );
    }
}
