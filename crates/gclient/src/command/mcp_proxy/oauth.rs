use std::net::IpAddr;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use gobby_core::json::{dumps, Json, PYTHON};
use reqwest::{Method, StatusCode, Url};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::Command;

use super::{cwd_project, get, items, printed, reply_body, OUTSIDE_PROJECT};
use crate::command::daemon_probe::HEALTH_PATH;
use crate::command::operator::{
    escape_terminal_text, project_json_id, OperatorClient, OperatorOutput,
};
use crate::command::operator_dispatch::OperatorContext;
use crate::command::rollback::python_repr;
use crate::command::CommandError;

const SERVERS: &[&str] = &["api", "mcp", "servers"];
const SHAPE_LIMIT: u64 = 4096;
const SHAPE_DEADLINE: Duration = Duration::from_secs(15);
const RELAY_LINE_LIMIT: u64 = 64;
const LOGIN_ERROR_LIMIT: u64 = 4096;
const LOGIN_FAILED: &str = "OAuth authorization failed";
const LOGIN_TIMED_OUT: &str = "OAuth authorization timed out; run auth again to retry";
const UPDATE_FAILED: &str = "Credentials saved, but updating the daemon connection failed";
const SHAPE_FAILED: &str = "Could not read the stored OAuth shape";
const LISTENER_UNVERIFIED: &str = "Cannot verify the local Gobby daemon listener";

pub(super) fn timeout(value: &str) -> Result<f64, String> {
    let seconds: f64 = value.parse().map_err(|_| {
        format!(
            "Invalid value for '--timeout': {} is not a valid float.",
            python_repr(value)
        )
    })?;
    if Duration::try_from_secs_f64(seconds).is_ok() && seconds >= 1.0 {
        Ok(seconds)
    } else {
        Err(
            "Invalid value for '--timeout': expected a finite duration of at least one second."
                .into(),
        )
    }
}

pub(super) async fn auth(
    context: &OperatorContext,
    name: &str,
    global: bool,
    timeout: f64,
    emit_relay: &mut (dyn FnMut(&str) + Send),
) -> Result<OperatorOutput, CommandError> {
    let url = local_url(context)?;
    let listener = listener::prove(&context.gobby_home, &url).await?;
    let anonymous = OperatorClient::new(url.as_str(), None)?;
    let health = anonymous
        .request(Method::GET, HEALTH_PATH, &[], None, None)
        .await;
    if !health.is_ok_and(|reply| reply.status == StatusCode::OK) {
        return Err(refusal("Gobby daemon is not running"));
    }

    listener.verify().await?;
    let key = gobby_core::local_token::read_api_key_for(&context.gobby_home).ok();
    let client = OperatorClient::new(url.as_str(), key.as_deref().map(str::trim))?;
    let project = if global {
        None
    } else {
        Some(
            cwd_project(&context.cwd, &client)
                .await?
                .ok_or_else(|| refusal(OUTSIDE_PROJECT))?,
        )
    };
    let scope = scope(project.as_deref());
    let query = project
        .as_deref()
        .map_or(("scope", "global"), |id| ("project_id", id));
    listener.verify().await?;
    let servers = get(&client, SERVERS, &[query]).await?;
    let found = items(servers.get("servers")).iter().any(|server| {
        server.get("name").and_then(Value::as_str) == Some(name)
            && server.get("scope").and_then(Value::as_str) == Some(scope)
    });
    if !found {
        return Err(missing_server(name, scope));
    }

    let timeout = timeout.to_string();
    let child = command(context, name, project.as_deref(), &["--timeout", &timeout])?;
    login(child, name, emit_relay).await?;

    // The browser flow may have outlasted the daemon that admitted this request.
    listener
        .verify()
        .await
        .map_err(|_| refusal(UPDATE_FAILED))?;
    let mut body = json!({"requires_oauth": true, "scope": scope});
    if let Some(project) = project {
        body["project_id"] = Value::String(project);
    }
    let result = client
        .request(
            Method::PUT,
            &["api", "mcp", "servers", name],
            &[],
            None,
            Some(&body),
        )
        .await;
    if !result
        .and_then(reply_body)
        .is_ok_and(|body| body.get("success") == Some(&Value::Bool(true)))
    {
        return Err(refusal(UPDATE_FAILED));
    }
    Ok(printed(format!(
        "Authorized MCP server: {}\n",
        escape_terminal_text(name)
    )))
}

async fn login(
    mut command: Command,
    name: &str,
    emit_relay: &mut (dyn FnMut(&str) + Send),
) -> Result<(), CommandError> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| refusal(LOGIN_FAILED))?;
    let stdout = child.stdout.take().ok_or_else(|| refusal(LOGIN_FAILED))?;
    let stderr = child.stderr.take().ok_or_else(|| refusal(LOGIN_FAILED))?;
    let (status, (), stderr) = tokio::try_join!(
        child.wait(),
        forward_relay(stdout, name, emit_relay),
        read_login_error(stderr)
    )
    .map_err(|_| refusal(LOGIN_FAILED))?;
    if status.success() {
        return Ok(());
    }
    if stderr.trim_ascii() == b"Error: OAuth authorization timed out" {
        return Err(refusal(LOGIN_TIMED_OUT));
    }
    Err(refusal(LOGIN_FAILED))
}

async fn forward_relay(
    stdout: impl AsyncRead + Unpin,
    name: &str,
    emit: &mut (dyn FnMut(&str) + Send),
) -> std::io::Result<()> {
    // The relay is the first line. Drain the rest, including the child's success line.
    let mut stdout = BufReader::new(stdout);
    let mut line = Vec::new();
    (&mut stdout)
        .take(RELAY_LINE_LIMIT)
        .read_until(b'\n', &mut line)
        .await?;
    if let Some(address) = relay_address(&line) {
        emit(&format!(
            "Authorize {} in your browser:\n{address}\n",
            escape_terminal_text(name)
        ));
    }
    tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await?;
    Ok(())
}

fn relay_address(line: &[u8]) -> Option<&str> {
    let address = std::str::from_utf8(line.strip_suffix(b"\n")?).ok()?;
    let text = address
        .strip_prefix("http://127.0.0.1:")?
        .strip_suffix('/')?;
    let port = text.parse::<u16>().ok()?;
    (port != 0 && port.to_string() == text).then_some(address)
}

async fn read_login_error(mut stderr: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    (&mut stderr)
        .take(LOGIN_ERROR_LIMIT)
        .read_to_end(&mut bytes)
        .await?;
    tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await?;
    Ok(bytes)
}

pub(super) async fn shape(
    context: &OperatorContext,
    name: &str,
    global: bool,
) -> Result<OperatorOutput, CommandError> {
    let project = if global {
        None
    } else {
        Some(project_json_id(&context.cwd).ok_or_else(|| refusal(OUTSIDE_PROJECT))?)
    };
    let mut child = command(context, name, project.as_deref(), &["--shape"])?
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| refusal(SHAPE_FAILED))?;
    let stdout = child.stdout.take().ok_or_else(|| refusal(SHAPE_FAILED))?;
    let stderr = child.stderr.take().ok_or_else(|| refusal(SHAPE_FAILED))?;
    let captured = async {
        tokio::try_join!(
            child.wait(),
            read_shape_pipe(stdout),
            read_shape_pipe(stderr)
        )
    };
    let (status, stdout, stderr) = tokio::time::timeout(SHAPE_DEADLINE, captured)
        .await
        .map_err(|_| refusal(SHAPE_FAILED))?
        .map_err(|_| refusal(SHAPE_FAILED))?;
    if !status.success() {
        if stderr.trim_ascii() == b"Error: No MCP server in the requested scope" {
            return Err(missing_server(name, scope(project.as_deref())));
        }
        return Err(refusal(SHAPE_FAILED));
    }
    let shape = shape_json(&stdout)?;
    Ok(printed(format!("{shape}\n")))
}

fn command(
    context: &OperatorContext,
    name: &str,
    project: Option<&str>,
    options: &[&str],
) -> Result<Command, CommandError> {
    let daemon = context.gdaemon()?;
    let mut arguments = vec!["mcp-auth"];
    if let Some(id) = project {
        arguments.extend(["--project-id", id]);
    }
    arguments.extend_from_slice(options);
    arguments.extend(["--", name]);
    let mut command = daemon.command(arguments, &[]);
    command
        .env("GOBBY_HOME", &context.gobby_home)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    Ok(command)
}

async fn read_shape_pipe(pipe: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.take(SHAPE_LIMIT + 1).read_to_end(&mut bytes).await?;
    if bytes.len() as u64 > SHAPE_LIMIT {
        return Err(std::io::Error::other(SHAPE_FAILED));
    }
    Ok(bytes)
}

fn shape_json(bytes: &[u8]) -> Result<String, CommandError> {
    const FIELDS: &[(&str, &str)] = &[
        ("client", "OAuthClientInformationFull"),
        ("expires_at", "float"),
        ("issuer", "str"),
        ("metadata", "OAuthMetadata"),
        ("resource", "ProtectedResourceMetadata"),
        ("tokens", "OAuthToken"),
    ];
    let record: Value = serde_json::from_slice(bytes).map_err(|_| refusal(SHAPE_FAILED))?;
    let values = FIELDS
        .iter()
        .map(|&(field, tag)| {
            let value = match record.get(field) {
                Some(Value::Null) => Json::Null,
                Some(Value::String(kind)) if kind == tag => Json::Str(tag.to_owned()),
                _ => return Err(refusal(SHAPE_FAILED)),
            };
            Ok((field.to_owned(), value))
        })
        .collect::<Result<_, _>>()?;
    dumps(&Json::Object(values), PYTHON).map_err(|_| refusal(SHAPE_FAILED))
}

fn local_url(context: &OperatorContext) -> Result<Url, CommandError> {
    let address = context
        .daemon_url()
        .map_err(|_| refusal(LISTENER_UNVERIFIED))?;
    let mut url = Url::parse(&address).map_err(|_| refusal(LISTENER_UNVERIFIED))?;
    if url.host_str() == Some("localhost") {
        url.set_host(Some("127.0.0.1"))
            .map_err(|_| refusal(LISTENER_UNVERIFIED))?;
    }
    let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
    if !host
        .parse::<IpAddr>()
        .is_ok_and(|address| address.is_loopback())
    {
        return Err(refusal(LISTENER_UNVERIFIED));
    }
    Ok(url)
}

fn scope(project: Option<&str>) -> &'static str {
    if project.is_some() {
        "project"
    } else {
        "global"
    }
}

fn missing_server(name: &str, scope: &str) -> CommandError {
    refusal(&format!(
        "No MCP server {} in {scope} scope",
        python_repr(name)
    ))
}

fn refusal(message: &str) -> CommandError {
    CommandError {
        code: 1,
        message: message.to_owned(),
    }
}

mod listener {
    use super::{refusal, CommandError, Path, Url, LISTENER_UNVERIFIED};

    #[cfg(unix)]
    use crate::command::daemon_probe::{listener_owner, ListenerOwner};
    #[cfg(unix)]
    use gobby_core::pid_file::{read_checked_daemon, CheckedDaemonIdentity};
    #[cfg(unix)]
    use std::path::PathBuf;

    pub(super) struct Listener {
        #[cfg(unix)]
        pid_file: PathBuf,
        #[cfg(unix)]
        identity: CheckedDaemonIdentity,
        #[cfg(unix)]
        port: u16,
    }

    #[cfg(unix)]
    pub(super) async fn prove(home: &Path, url: &Url) -> Result<Listener, CommandError> {
        let pid_file = home.join("gobby.pid");
        let identity = checked(&pid_file)
            .await
            .ok_or_else(|| refusal(LISTENER_UNVERIFIED))?;
        let port = url
            .port_or_known_default()
            .ok_or_else(|| refusal(LISTENER_UNVERIFIED))?;
        let listener = Listener {
            pid_file,
            identity,
            port,
        };
        listener.verify().await?;
        Ok(listener)
    }

    #[cfg(not(unix))]
    pub(super) async fn prove(_home: &Path, _url: &Url) -> Result<Listener, CommandError> {
        Err(refusal(LISTENER_UNVERIFIED))
    }

    impl Listener {
        pub(super) async fn verify(&self) -> Result<(), CommandError> {
            #[cfg(unix)]
            if matches!(
                listener_owner(self.identity.pid, self.port).await,
                Ok(ListenerOwner::Daemon)
            ) && checked(&self.pid_file).await.as_ref() == Some(&self.identity)
            {
                return Ok(());
            }
            Err(refusal(LISTENER_UNVERIFIED))
        }
    }

    #[cfg(unix)]
    async fn checked(pid_file: &Path) -> Option<CheckedDaemonIdentity> {
        let pid_file = pid_file.to_owned();
        tokio::task::spawn_blocking(move || read_checked_daemon(&pid_file))
            .await
            .ok()?
            .ok()?
    }
}
