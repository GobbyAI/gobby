//! Config-bound transport for the admitted AI routes.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use gobby_ai::EndpointHealthHttp;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, GenerationTransportError, HostRequest, HostResponse,
    TransportError,
};
use gobby_ai::llm::readiness::{lm_studio_load_id, strip_local_prefix};
use gobby_core::child::{
    CancelSignal, Capture, ChildSpec, EnvPolicy, LeaderExit, LookupMode, ProviderEnvironment,
    RunOutcome, RunSpec, resolve_executable, run,
};
use gobby_core::route_family::BoxFut;
use hyper::http::header::{AUTHORIZATION, CONTENT_TYPE};
use hyper::http::{Method, Uri};
use hyper_rustls::ConfigBuilderExt;
use rand::Rng;
use tokio_rustls::rustls::{ClientConfig, crypto::ring};

use crate::ai_transport::{AiHttpTransport, Destination, REFUSED_DESTINATION, SystemResolver};

use super::generation_host::SnapshotReceiver;

pub(super) fn absolute_search_path() -> Option<OsString> {
    std::env::var_os("PATH").and_then(|path| {
        std::env::join_paths(std::env::split_paths(&path).filter(|p| p.is_absolute())).ok()
    })
}

pub(super) fn resolve_ai_program(name: &str, search_path: Option<&OsStr>) -> Option<PathBuf> {
    resolve_executable(
        OsStr::new(name),
        Path::new("/"),
        search_path,
        LookupMode::AbsolutePathOnly,
    )
    .map(PathBuf::from)
}

const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_COMMAND_BYTES: usize = 64 * 1024;
const MAX_COMMAND_TIME: Duration = Duration::from_secs(300);

#[cfg(all(test, unix))]
type TransportFixture = Arc<dyn Fn(Destination) -> AiHttpTransport + Send + Sync>;

struct SnapshotWarnings {
    snapshot: Weak<AiConfigSnapshot>,
    endpoints: BTreeMap<String, Arc<AtomicBool>>,
}

pub(super) struct NativeHost {
    config: SnapshotReceiver,
    secrets: Arc<dyn SecretSource>,
    tls: ClientConfig,
    search_path: Option<OsString>,
    plaintext_warnings: Mutex<Vec<SnapshotWarnings>>,
    #[cfg(all(test, unix))]
    test_transport: Option<TransportFixture>,
}

impl NativeHost {
    pub(super) fn new(
        config: SnapshotReceiver,
        secrets: Arc<dyn SecretSource>,
    ) -> anyhow::Result<Self> {
        let tls = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_webpki_roots()
            .with_no_client_auth();
        Ok(Self {
            config,
            secrets,
            tls,
            search_path: absolute_search_path(),
            plaintext_warnings: Mutex::default(),
            #[cfg(all(test, unix))]
            test_transport: None,
        })
    }

    fn transport(&self, destination: Destination) -> AiHttpTransport {
        #[cfg(all(test, unix))]
        if let Some(transport) = &self.test_transport {
            return transport(destination);
        }
        AiHttpTransport::new(
            vec![destination],
            Arc::new(SystemResolver),
            self.tls.clone(),
            MAX_RESPONSE_BYTES,
        )
    }

    fn model_transport(
        &self,
        mut destination: Destination,
        config: &Arc<AiConfigSnapshot>,
        endpoint: impl FnOnce() -> String,
    ) -> AiHttpTransport {
        if destination.is_private_http() {
            let snapshot = Arc::downgrade(config);
            let mut warnings = self
                .plaintext_warnings
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            warnings.retain(|entry| entry.snapshot.strong_count() != 0);
            let index = match warnings
                .iter()
                .position(|entry| entry.snapshot.ptr_eq(&snapshot))
            {
                Some(index) => index,
                None => {
                    warnings.push(SnapshotWarnings {
                        snapshot,
                        endpoints: BTreeMap::new(),
                    });
                    warnings.len() - 1
                }
            };
            let warned = Arc::clone(warnings[index].endpoints.entry(endpoint()).or_default());
            destination.set_plaintext_warning(warned);
        }
        self.transport(destination)
    }

    async fn embedding(&self, request: HostRequest) -> Result<HostResponse, TransportError> {
        let mut active = self.config.clone();
        let config = active.borrow_and_update().clone().ok_or_else(refused)?;
        let binding = config
            .embedding_binding(self.secrets.as_ref())
            .await
            .map_err(|_| refused())?;
        let key = binding.api_key.as_deref().filter(|key| !key.is_empty());
        let base = binding
            .api_base
            .as_deref()
            .map(str::trim)
            .filter(|base| !base.is_empty())
            .or_else(|| key.map(|_| "https://api.openai.com/v1"))
            .ok_or_else(refused)?;
        let (leaf, credential) = match request.method {
            Method::POST => ("embeddings", Some(key.unwrap_or("unused"))),
            Method::GET => ("models", key),
            _ => return Err(refused()),
        };
        if request.url != format!("{}/{leaf}", base.trim_end_matches('/'))
            || !matches_credential(&request, credential)
            || active.has_changed().unwrap_or(true)
        {
            return Err(refused());
        }
        let destination = Destination::configured_model(base).ok_or_else(refused)?;
        let transport = self.model_transport(destination, &config, || "ai.embeddings".to_owned());
        tokio::select! {
            biased;
            _ = active.changed() => Err(refused()),
            result = transport.send(request) => result,
        }
    }

    /// The installed Antigravity binary, when `argv` is one of its two read-only probes and
    /// names that binary by its resolved path.
    fn antigravity_probe(&self, program: &str, args: &[&str]) -> Option<PathBuf> {
        if !matches!(
            args,
            ["--version"] | ["-p", "/usage", "--output-format", "json"]
        ) {
            return None;
        }
        let installed = self.which("agy")?.canonicalize().ok()?;
        (installed.to_str() == Some(program)).then_some(installed)
    }

    /// Runs one admitted command with a cleared environment and bounded time and output.
    async fn execute(
        &self,
        executable: PathBuf,
        args: &[&str],
        mut overlay: ProviderEnvironment,
        leader_exit: LeaderExit,
        timeout: Duration,
    ) -> Result<CommandOutput, CommandError> {
        if let Some(path) = &self.search_path {
            overlay.insert("PATH".into(), path.clone());
        }
        let environment = ["HOME", "USER", "LOGNAME"]
            .into_iter()
            .filter_map(|name| std::env::var_os(name).map(|value| (name.into(), value)))
            .collect();
        let spec = RunSpec {
            child: ChildSpec::new(executable, Path::new("/")).args(args).env(
                environment,
                EnvPolicy::Clear {
                    allow: &["HOME", "USER", "LOGNAME"],
                    overlay,
                },
            ),
            stdin: None,
            stdout: Capture::Head(MAX_COMMAND_BYTES),
            stderr: Capture::Head(MAX_COMMAND_BYTES),
            leader_exit,
        };
        let deadline = Instant::now() + timeout.min(MAX_COMMAND_TIME);
        let (code, capture) = match run(spec, deadline, CancelSignal::new()).await {
            RunOutcome::Exited { code, capture, .. } => (Some(code), capture),
            RunOutcome::Signaled { capture, .. } => (None, capture),
            RunOutcome::TimedOut { .. } => return Err(CommandError::Timeout),
            _ => return Err(command_refused()),
        };
        if capture.io.is_some()
            || capture.stdout_total > MAX_COMMAND_BYTES as u64
            || capture.stderr_total > MAX_COMMAND_BYTES as u64
        {
            return Err(CommandError::Other("AI command output unavailable".into()));
        }
        Ok(CommandOutput {
            code,
            stdout: String::from_utf8_lossy(&capture.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&capture.stderr).into_owned(),
        })
    }
}

impl AiHost for NativeHost {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(self.embedding(request))
    }

    fn allows_generation(&self, config: &AiConfigSnapshot, endpoint: &str) -> bool {
        endpoint_destination(&mut self.config.clone(), config, endpoint).is_some()
    }

    fn send_generation<'a>(
        &'a self,
        config: &'a AiConfigSnapshot,
        endpoint: &'a str,
        has_key: bool,
        request: HostRequest,
    ) -> BoxFut<'a, Result<HostResponse, GenerationTransportError>> {
        Box::pin(async move {
            let refused = GenerationTransportError::AuthorityRefused;
            if has_key != request.headers.contains_key(AUTHORIZATION)
                || request
                    .headers
                    .keys()
                    .any(|name| name != AUTHORIZATION && name != CONTENT_TYPE)
            {
                return Err(refused);
            }
            let mut active = self.config.clone();
            let (snapshot, destination) =
                endpoint_destination(&mut active, config, endpoint).ok_or(refused)?;
            let transport = self.model_transport(destination, &snapshot, || {
                format!("ai.generation.endpoints.{endpoint}")
            });
            tokio::select! {
                biased;
                _ = active.changed() => Err(GenerationTransportError::AuthorityRefused),
                result = transport.send(request) => result.map_err(GenerationTransportError::Hop),
            }
        })
    }

    fn run(
        &self,
        argv: &[&str],
        timeout: Duration,
    ) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        let argv: Vec<_> = argv.iter().map(|arg| (*arg).to_owned()).collect();
        Box::pin(async move {
            let [program, args @ ..] = argv.as_slice() else {
                return Err(command_refused());
            };
            let args = args.iter().map(String::as_str).collect::<Vec<_>>();
            if let Some(executable) = self.antigravity_probe(program, &args) {
                // A daemon probe must not run Gobby's own hooks.
                let mut overlay = ProviderEnvironment::new();
                overlay.insert("GOBBY_HOOKS_DISABLED".into(), "1".into());
                return self
                    .execute(executable, &args, overlay, LeaderExit::AwaitEof, timeout)
                    .await;
            }
            let mut active = self.config.clone();
            let config = active
                .borrow_and_update()
                .clone()
                .ok_or_else(command_refused)?;
            let binding = config
                .embedding_binding(self.secrets.as_ref())
                .await
                .map_err(|_| command_refused())?;
            let uri = binding
                .api_base
                .as_deref()
                .and_then(|base| base.trim().parse::<Uri>().ok())
                .ok_or_else(command_refused)?;
            let host = uri.host().ok_or_else(command_refused)?;
            if !is_loopback(host) || !matches!(uri.scheme_str(), Some("http" | "https")) {
                return Err(command_refused());
            }
            let active_model = strip_local_prefix(&binding.model);
            let leader_exit = match (program.as_str(), uri.port_u16(), args.as_slice()) {
                // A successful start is allowed to leave the local server running.
                ("lms", Some(1234), ["server", "start"]) => LeaderExit::Return,
                ("lms", Some(1234), ["server", "status"] | ["ps"]) => LeaderExit::AwaitEof,
                ("lms", Some(1234), ["load", model, "-y"])
                    if *model == lm_studio_load_id(active_model) && model_operand(model) =>
                {
                    LeaderExit::AwaitEof
                }
                ("ollama", Some(11434), ["pull", model])
                    if *model == active_model && model_operand(model) =>
                {
                    LeaderExit::AwaitEof
                }
                _ => return Err(command_refused()),
            };
            let executable = self.which(program).ok_or(CommandError::NotFound)?;
            let mut overlay = ProviderEnvironment::new();
            if program == "ollama" {
                let scheme = uri.scheme_str().ok_or_else(command_refused)?;
                overlay.insert(
                    "OLLAMA_HOST".into(),
                    format!("{scheme}://{host}:11434").into(),
                );
            }
            if active.has_changed().unwrap_or(true) {
                return Err(command_refused());
            }
            tokio::select! {
                biased;
                _ = active.changed() => Err(command_refused()),
                result = self.execute(executable, &args, overlay, leader_exit, timeout) => result,
            }
        })
    }

    fn which(&self, name: &str) -> Option<PathBuf> {
        if !matches!(
            name,
            "claude" | "codex" | "droid" | "grok" | "agy" | "lms" | "ollama"
        ) {
            return None;
        }
        resolve_ai_program(name, self.search_path.as_deref())
    }

    fn jitter(&self, low: f64, high: f64) -> f64 {
        rand::thread_rng().gen_range(low..=high)
    }
}

impl EndpointHealthHttp for NativeHost {
    fn send(
        &self,
        snapshot: Arc<AiConfigSnapshot>,
        name: String,
        request: HostRequest,
    ) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            if request.method != Method::GET
                || request.headers.keys().any(|name| name != AUTHORIZATION)
            {
                return Err(refused());
            }
            // The health owner holds the sampled snapshot and cancels this future on publication.
            // Match the probe's exact model-list URL to its configured endpoint before dialing.
            let endpoint = snapshot
                .generation_endpoints()
                .remove(&name)
                .ok_or_else(refused)?;
            let uri: Uri = endpoint.api_base.parse().map_err(|_| refused())?;
            let authority = uri.authority().ok_or_else(refused)?;
            let scheme = uri.scheme_str().ok_or_else(refused)?;
            if request.url != format!("{scheme}://{authority}/v1/models") {
                return Err(refused());
            }
            let destination =
                Destination::configured_model(&endpoint.api_base).ok_or_else(refused)?;
            let transport = self.model_transport(destination, &snapshot, || {
                format!("ai.generation.endpoints.{name}")
            });
            transport.send(request).await
        })
    }
}

fn matches_credential(request: &HostRequest, key: Option<&str>) -> bool {
    let mut credentials = request.headers.get_all(AUTHORIZATION).iter();
    let matches = match (credentials.next(), key) {
        (None, None) => true,
        (Some(header), Some(key)) => header.as_bytes() == format!("Bearer {key}").as_bytes(),
        _ => false,
    };
    matches
        && credentials.next().is_none()
        && request
            .headers
            .keys()
            .all(|name| name == AUTHORIZATION || name == CONTENT_TYPE)
}

fn endpoint_destination(
    active: &mut SnapshotReceiver,
    config: &AiConfigSnapshot,
    endpoint: &str,
) -> Option<(Arc<AiConfigSnapshot>, Destination)> {
    if active.has_changed().is_err() {
        return None;
    }
    let snapshot = active.borrow_and_update().clone()?;
    if !std::ptr::eq(snapshot.as_ref(), config) {
        return None;
    }
    let destination =
        Destination::configured_model(&config.generation_endpoints().remove(endpoint)?.api_base)?;
    Some((snapshot, destination))
}

fn is_loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn model_operand(model: &str) -> bool {
    !model.is_empty()
        && !model.starts_with('-')
        && !model
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
}

fn command_refused() -> CommandError {
    CommandError::Other("AI command is unavailable".into())
}

fn refused() -> TransportError {
    TransportError::Other(REFUSED_DESTINATION.into())
}

#[cfg(all(test, unix))]
mod endpoint_policy_tests;

#[cfg(all(test, unix))]
mod tests;
