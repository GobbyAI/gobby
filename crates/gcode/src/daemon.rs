//! Operator-authenticated daemon clients for global gcode commands.

use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;

use crate::cli_error::CliError;
use crate::models::IndexedProject;
use gobby_core::grant::{GrantError, reject_remote_endpoint};
use gobby_core::local_token::apply_bearer_header;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const PRUNE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, Copy)]
enum DaemonRequestKind {
    Projects,
    Prune,
}

impl DaemonRequestKind {
    fn noun(self) -> &'static str {
        match self {
            Self::Projects => "project listing",
            Self::Prune => "prune",
        }
    }

    fn error_code(self) -> &'static str {
        match self {
            Self::Projects => "project_request",
            Self::Prune => "prune_request",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookedUpProject {
    pub id: String,
    pub root: PathBuf,
    pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize, serde::Serialize)]
pub struct GlobalPruneOutcome {
    #[serde(default)]
    pub completed: Vec<String>,
    #[serde(default)]
    pub failed: Vec<serde_json::Value>,
    #[serde(default)]
    pub skipped: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct ProjectListing {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    deleted_at: Option<String>,
    #[serde(default)]
    checkout: Option<ProjectCheckoutListing>,
    #[serde(default)]
    total_files: Option<usize>,
    #[serde(default)]
    total_symbols: Option<usize>,
    #[serde(default)]
    last_indexed_at: Option<String>,
    #[serde(default)]
    index_duration_ms: Option<u64>,
    #[serde(default)]
    total_eligible_files: Option<usize>,
    #[serde(default)]
    indexer_version: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ProjectCheckoutListing {
    root_path: String,
}

impl ProjectListing {
    fn root_path(&self) -> String {
        self.checkout
            .as_ref()
            .map(|checkout| checkout.root_path.clone())
            .unwrap_or_default()
    }

    fn matches_name(&self, name: &str) -> bool {
        let root = self.root_path();
        self.name == name
            || self.display_name.as_deref() == Some(name)
            || PathBuf::from(&root)
                .file_name()
                .is_some_and(|file| file == name)
            || root == name
    }
}

pub fn lookup_project_by_name(name: &str) -> Result<LookedUpProject, CliError> {
    unique_project_by_name(fetch_projects()?, name)
}

fn unique_project_by_name(
    listings: Vec<ProjectListing>,
    name: &str,
) -> Result<LookedUpProject, CliError> {
    let mut matches = Vec::new();
    for project in listings
        .into_iter()
        .filter(|project| project.deleted_at.is_none() && project.matches_name(name))
        .filter_map(looked_up_project)
    {
        if matches.iter().all(|existing: &LookedUpProject| {
            existing.id != project.id || existing.root != project.root
        }) {
            matches.push(project);
        }
    }
    match matches.as_slice() {
        [] => Err(CliError {
            code: "project_not_found",
            message: format!("Project '{name}' not found"),
            recovery: None,
            exit_status: 2,
        }),
        [_] => Ok(matches
            .into_iter()
            .next()
            .expect("one name match is present")),
        _ => {
            let roots: Vec<String> = matches
                .iter()
                .map(|project| project.root.display().to_string())
                .collect();
            Err(CliError {
                code: "project_ambiguous",
                message: format!(
                    "Project '{name}' matches multiple roots ({}); specify a project path or id",
                    roots.join(", ")
                ),
                recovery: None,
                exit_status: 2,
            })
        }
    }
}

fn looked_up_project(project: ProjectListing) -> Option<LookedUpProject> {
    let root = project.root_path();
    if root.is_empty() {
        return None;
    }
    Some(LookedUpProject {
        id: project.id,
        name: project.name,
        root: PathBuf::from(root),
    })
}

pub fn list_projects() -> Result<Vec<IndexedProject>, CliError> {
    Ok(fetch_projects()?.into_iter().map(indexed_project).collect())
}

fn indexed_project(project: ProjectListing) -> IndexedProject {
    IndexedProject {
        id: project.id.clone(),
        root_path: project.root_path(),
        total_files: project.total_files.unwrap_or(0),
        total_symbols: project.total_symbols.unwrap_or(0),
        last_indexed_at: project.last_indexed_at.unwrap_or_default(),
        index_duration_ms: project.index_duration_ms.unwrap_or(0),
        total_eligible_files: project.total_eligible_files,
        indexer_version: project.indexer_version,
    }
}

pub fn post_code_index_prune(
    force: bool,
    retention_days: u32,
) -> Result<GlobalPruneOutcome, CliError> {
    let url = join_daemon_url("/api/code-index/prune")?;
    let request = apply_bearer_header(daemon_agent().post(&url).timeout(PRUNE_TIMEOUT));
    let response = request
        .send_json(json!({
            "force": force,
            "retention_days": retention_days,
        }))
        .map_err(|error| classify_transport(error, DaemonRequestKind::Prune))?;
    read_json(response, DaemonRequestKind::Prune)
}

fn fetch_projects() -> Result<Vec<ProjectListing>, CliError> {
    let url = join_daemon_url("/api/projects")?;
    let request = apply_bearer_header(daemon_agent().get(&url).timeout(REQUEST_TIMEOUT));
    let response = request
        .call()
        .map_err(|error| classify_transport(error, DaemonRequestKind::Projects))?;
    read_json(response, DaemonRequestKind::Projects)
}

/// A client of the daemon follows no redirect: ureq keeps custom headers on one.
/// A 3xx then reaches `read_json`'s status error.
fn daemon_agent() -> ureq::Agent {
    ureq::AgentBuilder::new().redirects(0).build()
}

fn join_daemon_url(path: &str) -> Result<String, CliError> {
    let base = gobby_core::daemon_url::daemon_url().map_err(|error| {
        CliError::grant(gobby_core::grant::GrantError::BootstrapConfig(
            error.to_string(),
        ))
    })?;
    reject_remote_endpoint(&base).map_err(CliError::grant)?;
    Ok(format!("{}{path}", base.trim_end_matches('/')))
}

fn read_json<T: serde::de::DeserializeOwned>(
    response: ureq::Response,
    kind: DaemonRequestKind,
) -> Result<T, CliError> {
    let status = response.status();
    let body = response.into_string().map_err(|error| CliError {
        code: "io",
        message: format!("{} io error: {error}", kind.noun()),
        recovery: None,
        exit_status: 1,
    })?;
    if !(200..300).contains(&status) {
        return Err(status_error(status, &body, kind));
    }
    serde_json::from_str(&body).map_err(|error| CliError {
        code: "malformed",
        message: format!("malformed {}: {error}", kind.noun()),
        recovery: None,
        exit_status: 2,
    })
}

fn status_error(status: u16, body: &str, kind: DaemonRequestKind) -> CliError {
    match status {
        // Surface only the daemon's typed rejection code, never the raw body.
        401 | 403 => CliError::grant(
            GrantError::from_presentation_http(status, body)
                .unwrap_or_else(|| GrantError::Unauthorized("forbidden".to_string())),
        ),
        _ => CliError {
            code: kind.error_code(),
            message: format!("{} failed ({status}): {}", kind.noun(), sanitize_body(body)),
            recovery: None,
            exit_status: 2,
        },
    }
}

fn sanitize_body(body: &str) -> String {
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    const MAX: usize = 120;
    let mut chars = collapsed.chars();
    let truncated: String = chars.by_ref().take(MAX).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

fn classify_transport(error: ureq::Error, kind: DaemonRequestKind) -> CliError {
    match error {
        ureq::Error::Status(status, response) => {
            let body = response.into_string().unwrap_or_default();
            status_error(status, &body, kind)
        }
        ureq::Error::Transport(transport) if is_timeout(&transport) => {
            CliError::grant(GrantError::Timeout)
        }
        ureq::Error::Transport(_) => CliError::grant(GrantError::DaemonRequired),
    }
}

fn is_timeout(transport: &ureq::Transport) -> bool {
    let mut source = std::error::Error::source(transport);
    while let Some(err) = source {
        if let Some(io) = err.downcast_ref::<std::io::Error>()
            && io.kind() == std::io::ErrorKind::TimedOut
        {
            return true;
        }
        source = err.source();
    }
    let rendered = transport.to_string().to_ascii_lowercase();
    rendered.contains("timed out") || rendered.contains("timeout")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(id: &str, name: &str, root: &str) -> ProjectListing {
        ProjectListing {
            id: id.to_string(),
            name: name.to_string(),
            display_name: None,
            deleted_at: None,
            checkout: Some(ProjectCheckoutListing {
                root_path: root.to_string(),
            }),
            total_files: None,
            total_symbols: None,
            last_indexed_at: None,
            index_duration_ms: None,
            total_eligible_files: None,
            indexer_version: None,
        }
    }

    #[test]
    fn lookup_project_by_name_errors_on_two_matches() {
        let error = unique_project_by_name(
            vec![
                listing("one", "gobby", "/tmp/a/gobby"),
                listing("two", "gobby", "/tmp/b/gobby"),
            ],
            "gobby",
        )
        .expect_err("ambiguous name");
        assert_eq!(error.code, "project_ambiguous");
        assert!(error.message.contains("/tmp/a/gobby"), "{}", error.message);
        assert!(error.message.contains("/tmp/b/gobby"), "{}", error.message);
        assert!(
            error.message.contains("specify a project path or id"),
            "{}",
            error.message
        );
    }

    #[test]
    fn lookup_project_by_name_returns_the_unique_match() {
        let found = unique_project_by_name(
            vec![
                listing("one", "gobby", "/tmp/a/gobby"),
                listing("two", "other", "/tmp/other"),
            ],
            "gobby",
        )
        .expect("unique name");
        assert_eq!(found.id, "one");
        assert_eq!(found.root, PathBuf::from("/tmp/a/gobby"));
    }

    #[test]
    fn status_error_names_auth_rejections_and_sanitizes_other_bodies() {
        let auth = status_error(401, "secret-token", DaemonRequestKind::Projects);
        assert_eq!(auth.code, "unauthorized");
        assert!(!auth.message.contains("secret-token"), "{}", auth.message);
        let typed = status_error(
            401,
            r#"{"error":"Request rejected","code":"route_not_permitted"}"#,
            DaemonRequestKind::Projects,
        );
        assert_eq!(
            typed.message,
            "daemon rejected the credential: route_not_permitted"
        );
        let prune = status_error(
            500,
            &format!("{}\n{}", "x".repeat(200), "y".repeat(200)),
            DaemonRequestKind::Prune,
        );
        assert_eq!(prune.code, "prune_request");
        assert!(prune.message.starts_with("prune failed (500):"));
        assert!(!prune.message.contains('\n'));
        assert!(prune.message.ends_with('…'));
        assert!(prune.message.len() < 180);
    }

    #[test]
    fn indexed_project_json_omits_zeroed_index_fields() {
        let payload = serde_json::to_value(&IndexedProject {
            id: "proj".to_string(),
            root_path: "/tmp/proj".to_string(),
            total_files: 0,
            total_symbols: 0,
            last_indexed_at: String::new(),
            index_duration_ms: 0,
            total_eligible_files: None,
            indexer_version: None,
        })
        .expect("json");
        assert_eq!(payload["id"], "proj");
        assert_eq!(payload["root_path"], "/tmp/proj");
        assert!(payload.get("total_files").is_none());
        assert!(payload.get("total_symbols").is_none());
        assert!(payload.get("last_indexed_at").is_none());
        assert!(payload.get("index_duration_ms").is_none());
    }

    #[test]
    fn indexed_project_maps_missing_listing_stats_to_defaults() {
        let mapped = indexed_project(listing("proj", "proj", "/tmp/proj"));
        assert_eq!(mapped.id, "proj");
        assert_eq!(mapped.root_path, "/tmp/proj");
        assert_eq!(mapped.total_files, 0);
        assert_eq!(mapped.total_symbols, 0);
        assert_eq!(mapped.last_indexed_at, "");
        assert_eq!(mapped.index_duration_ms, 0);
        assert_eq!(mapped.total_eligible_files, None);
    }

    #[test]
    fn bootstrap_daemon_url_configuration_error() {
        let home = tempfile::tempdir().unwrap();
        temp_env::with_vars(
            [
                ("GOBBY_HOME", Some(home.path().as_os_str())),
                ("GOBBY_DAEMON_URL", None),
                ("GOBBY_PORT", None),
                ("GOBBY_DAEMON_PORT", None),
            ],
            || {
                for value in ["123", "true", "[]", "{}"] {
                    std::fs::write(
                        home.path().join("bootstrap.yaml"),
                        format!("daemon_url: {value}\n"),
                    )
                    .unwrap();
                    let error = join_daemon_url("/api/projects").unwrap_err();
                    assert_eq!(error.code, "bootstrap_config");
                    assert_eq!(
                        error.message,
                        "bootstrap configuration error: daemon_url must be a string"
                    );
                    assert_eq!(error.exit_status, 2);
                }
            },
        );
    }

    /// Answers one request with `status` and `headers`, after sending `name`.
    fn answer_once(
        name: &'static str,
        status: &str,
        headers: String,
        sender: std::sync::mpsc::Sender<&'static str>,
    ) -> String {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a listener");
        let url = format!("http://{}", listener.local_addr().expect("local addr"));
        let response =
            format!("HTTP/1.1 {status}\r\n{headers}Content-Length: 0\r\nConnection: close\r\n\r\n");
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept a request");
            let mut request = BufReader::new(&mut stream);
            let mut content_length = 0;
            for line in (&mut request)
                .lines()
                .map(|line| line.expect("read a header line"))
                .take_while(|line| !line.is_empty())
            {
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    content_length = value.trim().parse().expect("parse request content length");
                }
            }
            // Closing with unread request bytes can reset the connection before the reply arrives.
            request
                .read_exact(&mut vec![0; content_length])
                .expect("drain request body");
            sender.send(name).expect("record the request");
            stream
                .write_all(response.as_bytes())
                .expect("write the response");
        });
        url
    }

    /// ureq keeps custom headers on a redirect, and a daemon client follows none.
    #[test]
    fn daemon_requests_do_not_follow_redirects() {
        let home = tempfile::tempdir().unwrap();
        let outcomes = ["/api/projects", "/api/code-index/prune"].map(|path| {
            let (sender, requests) = std::sync::mpsc::channel();
            let target = answer_once("target", "200 OK", String::new(), sender.clone());
            let daemon = answer_once(
                "daemon",
                "302 Found",
                format!("Location: {target}{path}\r\n"),
                sender,
            );
            temp_env::with_vars(
                [
                    ("GOBBY_HOME", Some(home.path().as_os_str())),
                    ("GOBBY_DAEMON_URL", Some(std::ffi::OsStr::new(&daemon))),
                ],
                || {
                    let code = match path {
                        "/api/projects" => list_projects().err().map(|error| error.code),
                        _ => post_code_index_prune(false, 30)
                            .err()
                            .map(|error| error.code),
                    };
                    (code, requests.try_iter().collect::<Vec<_>>())
                },
            )
        });
        assert_eq!(
            outcomes,
            [
                (Some("project_request"), vec!["daemon"]),
                (Some("prune_request"), vec!["daemon"]),
            ],
            "(error code returned, listeners each request reached)"
        );
    }
}
