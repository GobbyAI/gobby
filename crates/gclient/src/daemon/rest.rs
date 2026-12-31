use super::{
    Answer, AnswerRefusal, DaemonError, Page, ProjectRow, RosterEntry, RunRow, SessionRow,
    SourceStatus, TerminalRow, WorktreeRow, REQUEST_DEADLINE,
};
use reqwest::{Client, Method, Response, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::time::{timeout_at, Instant};

pub(crate) async fn project_rows(url: &str, token: &str) -> Result<Vec<ProjectRow>, DaemonError> {
    let base_url = Url::parse(url).map_err(protocol)?;
    RestClient::new(base_url, token.to_owned())?
        .projects(None)
        .await
}

#[derive(Debug, Clone)]
pub(super) struct RestClient {
    client: Client,
    base_url: Url,
    token: String,
}

impl RestClient {
    /// The client's own connect and total timeouts back the per-call
    /// deadline below. The builder fails only when the TLS backend or the
    /// resolver cannot start; `Client::default` would hit the same failure
    /// and panic, so it is reported to the connect instead.
    pub(super) fn new(base_url: Url, token: String) -> Result<Self, DaemonError> {
        let client = Client::builder()
            .connect_timeout(REQUEST_DEADLINE)
            .timeout(REQUEST_DEADLINE)
            // A client of the daemon follows no redirect: reqwest keeps custom
            // headers on one. A 3xx then reaches `status_error` as a protocol failure.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| DaemonError::Protocol {
                detail: format!("HTTP client could not start: {error}"),
            })?;
        Ok(Self {
            client,
            base_url,
            token,
        })
    }

    pub(super) async fn list_terminals(
        &self,
        project: &str,
        cursor: Option<&str>,
    ) -> Result<Page<TerminalRow>, DaemonError> {
        let mut url = self.url(&["api", "terminals"])?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("project_id", project);
            query.append_pair("states", "pending,live");
            if let Some(cursor) = cursor {
                query.append_pair("cursor", cursor);
            }
        }
        self.json(Method::GET, url, None).await
    }

    pub(super) async fn terminal(&self, terminal_id: &str) -> Result<TerminalRow, DaemonError> {
        let url = self.url(&["api", "terminals", terminal_id])?;
        self.json(Method::GET, url, None).await
    }

    pub(super) async fn pane_wake_policy(
        &self,
        terminal_id: &str,
    ) -> Result<Option<bool>, DaemonError> {
        let url = self.url(&["api", "terminals", terminal_id])?;
        let reply: PaneWakePolicy = self.json(Method::GET, url, None).await?;
        Ok(reply.no_wakes)
    }

    pub(super) async fn set_pane_wake_policy(
        &self,
        terminal_id: &str,
        no_wakes: bool,
    ) -> Result<bool, DaemonError> {
        let url = self.url(&["api", "terminals", terminal_id])?;
        let reply: PaneWakePolicy = self
            .json(Method::PATCH, url, Some(json!({ "no_wakes": no_wakes })))
            .await?;
        reply
            .no_wakes
            .ok_or_else(|| protocol("Missing pane wake policy"))
    }

    pub(super) async fn reset_pane_wakes(&self) -> Result<u64, DaemonError> {
        let url = self.url(&["api", "terminals", "reset-wakes"])?;
        let reply: ResetWakes = self.json(Method::POST, url, None).await?;
        Ok(reply.cleared)
    }

    pub(super) async fn roster(&self) -> Result<Vec<RosterEntry>, DaemonError> {
        Ok(self.roster_snapshot().await?.entries)
    }

    pub(super) async fn roster_snapshot(&self) -> Result<AttentionRoster, DaemonError> {
        let url = self.url(&["api", "attention", "roster"])?;
        self.json(Method::GET, url, None).await
    }

    pub(super) async fn projects(
        &self,
        machine: Option<&str>,
    ) -> Result<Vec<ProjectRow>, DaemonError> {
        let url = self.project_read_url(&["api", "projects"], None, machine)?;
        self.json(Method::GET, url, None).await
    }

    pub(super) async fn config_version(&self) -> Result<Option<String>, DaemonError> {
        let url = self.url(&["api", "admin", "config"])?;
        let response: Value = self.json(Method::GET, url, None).await?;
        Ok(response
            .pointer("/config/server/version")
            .and_then(Value::as_str)
            .map(str::to_string))
    }

    pub(super) async fn source_status(
        &self,
        project: &str,
        machine: Option<&str>,
    ) -> Result<SourceStatus, DaemonError> {
        let url =
            self.project_read_url(&["api", "source-control", "status"], Some(project), machine)?;
        self.json(Method::GET, url, None).await
    }

    pub(super) async fn worktrees(
        &self,
        project: &str,
        machine: Option<&str>,
    ) -> Result<Vec<WorktreeRow>, DaemonError> {
        let url = self.project_read_url(
            &["api", "source-control", "worktrees"],
            Some(project),
            machine,
        )?;
        let envelope: Worktrees = self.json(Method::GET, url, None).await?;
        Ok(envelope.worktrees)
    }

    fn project_read_url(
        &self,
        path: &[&str],
        project: Option<&str>,
        machine: Option<&str>,
    ) -> Result<Url, DaemonError> {
        let mut url = self.url(path)?;
        if let Some(project) = project {
            url.query_pairs_mut().append_pair("project_id", project);
        }
        if let Some(machine) = machine {
            url.query_pairs_mut().append_pair("machine_id", machine);
        }
        Ok(url)
    }

    pub(super) async fn init_project(&self, path: &str) -> Result<ProjectRow, DaemonError> {
        let url = self.url(&["api", "projects", "init"])?;
        self.json(Method::POST, url, Some(serde_json::json!({"path": path})))
            .await
    }

    pub(super) async fn create_worktree(
        &self,
        project: &str,
        branch: &str,
        base: Option<&str>,
    ) -> Result<WorktreeRow, DaemonError> {
        let url = self.url(&["api", "source-control", "worktrees"])?;
        let mut body = serde_json::json!({
            "project_id": project,
            "branch_name": branch,
            "workspace_role": "client",
        });
        if let Some(base) = base {
            body["base_branch"] = Value::String(base.to_owned());
        }
        self.json(Method::POST, url, Some(body)).await
    }

    pub(super) async fn delete_worktree(&self, worktree_id: &str) -> Result<(), DaemonError> {
        let url = self.url(&["api", "source-control", "worktrees", worktree_id])?;
        self.empty(Method::DELETE, url, None).await
    }

    /// Live sessions only, parked ones included: the sidebar shows every seat
    /// that can still be addressed, and the route caps a page at 1000, which
    /// covers a project's live set many times over.
    pub(super) async fn sessions(&self, project: &str) -> Result<Vec<SessionRow>, DaemonError> {
        let mut url = self.url(&["api", "sessions"])?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("project_id", project);
            query.append_pair("limit", "1000");
            for status in LIVE_SESSION_STATUSES {
                query.append_pair("status_in", status);
            }
        }
        let envelope: Sessions = self.json(Method::GET, url, None).await?;
        Ok(envelope.sessions)
    }

    pub(super) async fn agent_runs(&self, project: &str) -> Result<Vec<RunRow>, DaemonError> {
        let mut url = self.url(&["api", "agents", "runs"])?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("project_id", project);
            query.append_pair("limit", "50");
        }
        let envelope: Runs = self.json(Method::GET, url, None).await?;
        Ok(envelope.runs)
    }

    pub(super) async fn respond(
        &self,
        entry: &str,
        attention_id: &str,
        answer: &Answer,
    ) -> Result<(), DaemonError> {
        let url = self.url(&["api", "attention", entry, "respond"])?;
        let deadline = Instant::now() + REQUEST_DEADLINE;
        let body = Some(answer.response_body(attention_id));
        let response = self.exchange(deadline, Method::POST, url, body).await?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let by_status = status_only_error(&response);
        let body = error_body(deadline, response).await;
        if let Some(refusal) = body.as_deref().and_then(answer_refusal) {
            return Err(DaemonError::AnswerRefused(refusal));
        }
        Err(by_status.unwrap_or_else(|| body_error(status, body)))
    }

    pub(super) async fn mark_seen(
        &self,
        entry: &str,
        attention_id: &str,
    ) -> Result<(), DaemonError> {
        let url = self.url(&["api", "attention", entry, "seen"])?;
        self.empty(
            Method::POST,
            url,
            Some(serde_json::json!({"attention_id": attention_id})),
        )
        .await
    }

    fn url(&self, segments: &[&str]) -> Result<Url, DaemonError> {
        let mut url = self.base_url.clone();
        url.set_query(None);
        url.set_fragment(None);
        url.path_segments_mut()
            .map_err(|()| DaemonError::Protocol {
                detail: "daemon URL cannot be a base URL".into(),
            })?
            .clear()
            .extend(segments.iter().copied());
        Ok(url)
    }

    async fn send(
        &self,
        deadline: Instant,
        method: Method,
        url: Url,
        body: Option<Value>,
    ) -> Result<Response, DaemonError> {
        let response = self.exchange(deadline, method, url, body).await?;
        if response.status().is_success() {
            return Ok(response);
        }
        Err(status_error(deadline, response).await)
    }

    /// The daemon's response, whatever its status. One `deadline` bounds the
    /// whole call, connecting through reading the body, so a slow daemon parks
    /// a caller for `REQUEST_DEADLINE` at most.
    async fn exchange(
        &self,
        deadline: Instant,
        method: Method,
        url: Url,
        body: Option<Value>,
    ) -> Result<Response, DaemonError> {
        let label = format!("{method} {}", url.path());
        let mut request = self.client.request(method, url).bearer_auth(&self.token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        timeout_at(deadline, request.send())
            .await
            .map_err(|_| DaemonError::timeout(&label))?
            .map_err(|error| {
                if error.is_timeout() {
                    DaemonError::timeout(&label)
                } else {
                    DaemonError::Unavailable { retry_after: None }
                }
            })
    }

    async fn json<T: DeserializeOwned>(
        &self,
        method: Method,
        url: Url,
        body: Option<Value>,
    ) -> Result<T, DaemonError> {
        let deadline = Instant::now() + REQUEST_DEADLINE;
        let label = format!("{method} {}", url.path());
        let response = self.send(deadline, method, url, body).await?;
        // The client's total timeout can end the body read first; it is the
        // same deadline, so it reports the same way.
        // Read the complete HTTP body before validating JSON. A stopped daemon
        // can interrupt a successful response; that is retryable transport loss,
        // while malformed complete JSON remains a protocol failure.
        let bytes = timeout_at(deadline, response.bytes())
            .await
            .map_err(|_| DaemonError::timeout(&label))?
            .map_err(|error| {
                if error.is_timeout() {
                    DaemonError::timeout(&label)
                } else {
                    DaemonError::Unavailable { retry_after: None }
                }
            })?;
        super::nested_json::from_slice_nested(&bytes).map_err(protocol)
    }

    async fn empty(
        &self,
        method: Method,
        url: Url,
        body: Option<Value>,
    ) -> Result<(), DaemonError> {
        let deadline = Instant::now() + REQUEST_DEADLINE;
        self.send(deadline, method, url, body).await?;
        Ok(())
    }
}

#[derive(Deserialize)]
struct PaneWakePolicy {
    no_wakes: Option<bool>,
}

#[derive(Deserialize)]
struct ResetWakes {
    cleared: u64,
}

/// `LIVE_SESSION_STATUS_ORDER` in the daemon's session constants.
const LIVE_SESSION_STATUSES: [&str; 8] = [
    "active",
    "paused",
    "waiting",
    "idle",
    "interrupted",
    "awaiting_input",
    "awaiting_approval",
    "awaiting_handoff",
];

#[derive(Debug, Deserialize)]
struct Worktrees {
    #[serde(default)]
    worktrees: Vec<WorktreeRow>,
}

#[derive(Debug, Deserialize)]
struct Sessions {
    #[serde(default)]
    sessions: Vec<SessionRow>,
}

#[derive(Debug, Deserialize)]
struct Runs {
    #[serde(default)]
    runs: Vec<RunRow>,
}

#[derive(Debug, Deserialize)]
pub(super) struct AttentionRoster {
    pub(super) epoch: String,
    #[serde(deserialize_with = "super::ws::deserialize_safe_u64")]
    pub(super) seq: u64,
    pub(super) entries: Vec<RosterEntry>,
}

fn protocol(error: impl std::fmt::Display) -> DaemonError {
    DaemonError::Protocol {
        detail: error.to_string(),
    }
}

async fn status_error(deadline: Instant, response: Response) -> DaemonError {
    if let Some(error) = status_only_error(&response) {
        return error;
    }
    let status = response.status();
    body_error(status, error_body(deadline, response).await)
}

/// The failure a status names by itself; its body is not read.
fn status_only_error(response: &Response) -> Option<DaemonError> {
    let status = response.status();
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return Some(DaemonError::Unauthorized);
    }
    if status == StatusCode::NOT_FOUND {
        return Some(DaemonError::NotFound);
    }
    if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .map(Duration::from_secs);
        return Some(DaemonError::Unavailable { retry_after });
    }
    None
}

async fn error_body(deadline: Instant, response: Response) -> Option<String> {
    timeout_at(deadline, response.text())
        .await
        .ok()
        .and_then(Result::ok)
        .filter(|body| !body.is_empty())
}

fn body_error(status: StatusCode, body: Option<String>) -> DaemonError {
    protocol(body.unwrap_or_else(|| format!("daemon returned HTTP {status}")))
}

/// The refusal a respond reply's `detail.code` names. A stale episode means
/// that the prompt the person answered is over, as a changed prompt does.
fn answer_refusal(body: &str) -> Option<AnswerRefusal> {
    let body: Value = serde_json::from_str(body).ok()?;
    match body["detail"]["code"].as_str()? {
        "prompt_changed" | "stale_episode" => Some(AnswerRefusal::PromptChanged),
        "injection_failed" => Some(AnswerRefusal::NotDelivered),
        "injection_indeterminate" => Some(AnswerRefusal::Uncertain),
        _ => None,
    }
}

#[cfg(test)]
#[path = "rest/tests.rs"]
mod tests;
