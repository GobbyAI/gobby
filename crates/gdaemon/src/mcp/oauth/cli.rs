//! Explicit hub-side operator login. This command is outside the daemon's default routing.

use std::io::{self, Write as _};
use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use gobby_core::deployment::deployment_token;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_core::write_fence::WriteFence;
use gobby_runtime::secrets::SecretStore;
use reqwest::Url;
use reqwest::header::{self, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use uuid::Uuid;

use crate::lease::standby::LeaseOwner;
use crate::lease::{APPLICATION_PREFIX, ActiveDaemonLease, LeaseMode};
use crate::mcp::registry;
use crate::startup::hub::resolve_database_url;

use super::store::{Record, load_record};
use super::{OAuthError, OAuthService, OAuthTarget};

/// Execute the native OAuth login command or print the credential-free record shape.
pub fn run(
    name: &str,
    project: Option<Uuid>,
    timeout: f64,
    shape: bool,
    agent_seat: bool,
) -> Result<()> {
    if agent_seat {
        bail!("MCP OAuth login is available only from an operator session");
    }
    let timeout = Duration::try_from_secs_f64(timeout)
        .ok()
        .filter(|value| *value >= Duration::from_secs(1))
        .ok_or_else(|| anyhow::anyhow!("OAuth timeout must be at least one second"))?;
    let home = gobby_core::gobby_home().map_err(|_| OAuthError::Storage)?;
    let database = resolve_database_url().map_err(|_| OAuthError::Storage)?;
    let pool = Arc::new(
        Pool::build(
            &database,
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-mcp-oauth".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .map_err(|_| OAuthError::Storage)?,
    );
    let project = project
        .unwrap_or_else(|| Uuid::parse_str(GLOBAL_PROJECT_ID).expect("global project is a UUID"));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let row = registry::resolve(&pool, project, name)
            .await
            .map_err(|_| OAuthError::Storage)?;
        let Some(row) = row.filter(|row| row.project_id == project) else {
            bail!("No MCP server in the requested scope");
        };
        if !matches!(row.transport.as_str(), "http" | "sse") {
            bail!("MCP OAuth requires an HTTP or SSE server");
        }
        let mut target = OAuthTarget::from_config(
            row.project_id,
            row.id,
            row.url.as_deref().ok_or(OAuthError::DisallowedEndpoint)?,
        )?;
        if shape {
            let record = load_record(&SecretStore::new(pool, home), &target).await?;
            println!("{}", record_shape(&record));
            return Ok(());
        }
        let (lease, fence) = ObservedLease::read(Arc::clone(&pool), &home).await?;
        let secrets = SecretStore::new(Arc::clone(&pool), home.clone());
        target.probe_headers = resolve_probe_headers(&pool, &secrets, row).await?;
        pool.rebind_fence(fence.clone());
        let mut service = OAuthService::new(pool, home, fence);
        service.cli_lease = Some(lease);
        service.login(&target, timeout, open_browser).await?;
        println!("MCP server authorized");
        Ok(())
    })
}

async fn resolve_probe_headers(
    pool: &Pool,
    secrets: &SecretStore,
    mut row: registry::ServerRow,
) -> Result<HeaderMap, OAuthError> {
    if row.headers.is_none() {
        return Ok(HeaderMap::new());
    }
    // This is an operator-initiated discovery probe, not a launch. Use the shared
    // header substitution on a temporary row and keep the registered row untouched.
    row.requires_oauth = false;
    row.enabled = true;
    row.env = None;
    row.args = None;
    row.template_id = None;
    let spec = registry::spec::build_spec(pool, secrets, &row)
        .await
        .map_err(|_| OAuthError::Storage)?;
    let mut headers = HeaderMap::new();
    for (name, value) in spec.headers {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| OAuthError::Protocol)?;
        if [
            header::HOST,
            header::PROXY_AUTHORIZATION,
            header::CONTENT_LENGTH,
            header::TRANSFER_ENCODING,
            header::CONNECTION,
            header::UPGRADE,
        ]
        .contains(&name)
        {
            continue;
        }
        let mut value = HeaderValue::from_str(&value).map_err(|_| OAuthError::Protocol)?;
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    Ok(headers)
}

pub(super) struct ObservedLease {
    observer: ActiveDaemonLease,
    owner: LeaseOwner,
}

impl ObservedLease {
    async fn read(pool: Arc<Pool>, home: &Path) -> Result<(Self, WriteFence), OAuthError> {
        let machine = read_machine_id_from_home(home).map_err(|_| OAuthError::StaleLease)?;
        let deployment = deployment_token(home);
        let observer = ActiveDaemonLease::new(
            Arc::clone(&pool),
            &machine,
            &deployment,
            LeaseMode::Standalone,
        )
        .map_err(|_| OAuthError::StaleLease)?;
        let owner = observer
            .owner()
            .await
            .map_err(|_| OAuthError::StaleLease)?
            .filter(|owner| {
                owner
                    .application_name
                    .starts_with(&format!("{APPLICATION_PREFIX}{machine}:"))
            })
            .ok_or(OAuthError::StaleLease)?;
        let connection = pool.get().await.map_err(|_| OAuthError::Storage)?;
        let row = connection
            .query_opt(
                "SELECT fencing_epoch FROM deployment_runtime WHERE deployment_token = $1",
                &[&deployment],
            )
            .await
            .map_err(|_| OAuthError::Storage)?
            .ok_or(OAuthError::StaleLease)?;
        let epoch = row.try_get(0).map_err(|_| OAuthError::Storage)?;
        let lease = Self { observer, owner };
        lease.verify().await?;
        Ok((lease, WriteFence::new(&deployment, epoch)))
    }

    pub(super) async fn verify(&self) -> Result<(), OAuthError> {
        let owner = self
            .observer
            .owner()
            .await
            .map_err(|_| OAuthError::StaleLease)?;
        if owner.is_some_and(|owner| {
            owner.pid == self.owner.pid && owner.application_name == self.owner.application_name
        }) {
            Ok(())
        } else {
            Err(OAuthError::StaleLease)
        }
    }
}

fn record_shape(record: &Record) -> Value {
    json!({
        "tokens": record.tokens.as_ref().map(|_| "OAuthToken"),
        "client": record.client.as_ref().map(|_| "OAuthClientInformationFull"),
        "expires_at": record.expires_at.map(|_| "float"),
        "metadata": record.metadata.as_ref().map(|_| "OAuthMetadata"),
        "resource": record.resource.as_ref().map(|_| "ProtectedResourceMetadata"),
        "issuer": record.issuer.as_ref().map(|_| "str"),
    })
}

async fn open_browser(authorization: Url) -> io::Result<()> {
    // The OS launcher receives only the local relay URL. State and the authorization
    // parameters stay in memory and go directly to the browser over loopback.
    let relay = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let launch_url = format!("http://{}/", relay.local_addr()?);
    {
        let mut stdout = io::stdout().lock();
        let _ = writeln!(stdout, "{launch_url}");
        let _ = stdout.flush();
    }
    let mut launcher = if cfg!(target_os = "macos") {
        tokio::process::Command::new("open")
    } else if cfg!(target_os = "windows") {
        let mut command = tokio::process::Command::new("rundll32.exe");
        command.arg("url.dll,FileProtocolHandler");
        command
    } else {
        tokio::process::Command::new("xdg-open")
    };
    // The operator can open the relay manually if the OS launcher is unavailable.
    let _ = launcher
        .arg(launch_url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    loop {
        let (mut socket, peer) = relay.accept().await?;
        if !peer.ip().is_loopback() {
            continue;
        }
        let valid = tokio::time::timeout(Duration::from_secs(1), async {
            let mut reader = BufReader::new((&mut socket).take(8192));
            let mut line = Vec::new();
            reader.read_until(b'\n', &mut line).await?;
            if !matches!(
                line.as_slice(),
                b"GET / HTTP/1.1\r\n" | b"GET / HTTP/1.0\r\n"
            ) {
                return Ok::<_, io::Error>(false);
            }
            loop {
                line.clear();
                if reader.read_until(b'\n', &mut line).await? == 0 {
                    return Ok(false);
                }
                if line == b"\r\n" {
                    return Ok(true);
                }
            }
        })
        .await;
        if matches!(valid, Ok(Ok(true))) {
            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: {authorization}\r\nCache-Control: no-store\r\n\
                 Referrer-Policy: no-referrer\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            return socket.write_all(response.as_bytes()).await;
        }
    }
}
