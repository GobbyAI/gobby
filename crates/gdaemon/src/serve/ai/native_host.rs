//! Config-bound transport for the admitted AI routes.

use std::ffi::{OsStr, OsString};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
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

use crate::ai_transport::{
    AiHttpTransport, Destination, PeerScope, REFUSED_DESTINATION, SystemResolver,
};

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

pub(super) struct NativeHost {
    config: SnapshotReceiver,
    secrets: Arc<dyn SecretSource>,
    tls: ClientConfig,
    search_path: Option<OsString>,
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
        let transport = self.transport(destination(base).ok_or_else(refused)?);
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
            let destination = endpoint_destination(&mut active, config, endpoint).ok_or(refused)?;
            let transport = self.transport(destination);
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
            for endpoint in snapshot.generation_endpoints().into_values() {
                let uri: Uri = match endpoint.api_base.parse() {
                    Ok(uri) => uri,
                    Err(_) => continue,
                };
                let Some(authority) = uri.authority() else {
                    continue;
                };
                let Some(scheme) = uri.scheme_str() else {
                    continue;
                };
                if request.url != format!("{scheme}://{authority}/v1/models") {
                    continue;
                }
                let transport =
                    self.transport(destination(&endpoint.api_base).ok_or_else(refused)?);
                return transport.send(request).await;
            }
            Err(refused())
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
) -> Option<Destination> {
    if active.has_changed().is_err()
        || !active
            .borrow_and_update()
            .as_deref()
            .is_some_and(|current| std::ptr::eq(current, config))
    {
        return None;
    }
    destination(&config.generation_endpoints().remove(endpoint)?.api_base)
}

fn destination(base: &str) -> Option<Destination> {
    let uri: Uri = base.parse().ok()?;
    let peers = if is_loopback(uri.host()?) {
        PeerScope::Loopback
    } else if uri.scheme_str() == Some("https") {
        PeerScope::Public
    } else {
        return None;
    };
    Destination::new(base, peers)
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
mod tests {
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use gobby_core::config::embedding_keys;
    use serde_json::json;
    use tokio::sync::watch;

    use super::super::{DormantAiHost, publish_ai_config, tests::active_state};
    use super::*;
    use crate::ai_transport::{REFUSED_PEER, RESOLVE_FAILED, Resolve, validate_destination};

    pub(super) fn publish_endpoint(
        publisher: &watch::Sender<Option<Arc<AiConfigSnapshot>>>,
        revision: i64,
        base: &str,
    ) {
        publish_ai_config(
            Some(active_state(
                revision,
                json!({
                    "ai.generation.endpoints.fixture.api_base": base,
                    "ai.generation.endpoints.fixture.model": "fixture-model",
                }),
            )),
            "fixture",
            publisher,
            &AtomicBool::new(false),
        );
    }

    struct EndpointAnswers {
        addresses: Vec<SocketAddr>,
        calls: AtomicUsize,
        release: Option<Arc<tokio::sync::Notify>>,
    }

    impl Resolve for EndpointAnswers {
        fn resolve<'a>(
            &'a self,
            host: &'a str,
            port: u16,
        ) -> BoxFut<'a, std::io::Result<Vec<SocketAddr>>> {
            assert_eq!(host, "model.fixture.invalid");
            assert_eq!(port, 8443);
            self.calls.fetch_add(1, Ordering::Relaxed);
            Box::pin(async {
                if let Some(release) = &self.release {
                    release.notified().await;
                }
                Ok(self.addresses.clone())
            })
        }
    }

    pub(super) fn generation_request(url: String) -> HostRequest {
        HostRequest {
            method: Method::POST,
            url,
            headers: [(AUTHORIZATION, "Bearer fixture-key".parse().unwrap())]
                .into_iter()
                .collect(),
            body: bytes::Bytes::from_static(b"fixture prompt"),
            timeouts: gobby_ai::host::HostTimeouts {
                connect: Duration::from_secs(2),
                read: Duration::from_secs(2),
            },
        }
    }

    pub(super) fn generation_fixture(
        active: SnapshotReceiver,
        resolver: Arc<dyn Resolve>,
        peer: impl Fn(SocketAddr) -> SocketAddr + Send + Sync + 'static,
        tls: Option<ClientConfig>,
    ) -> NativeHost {
        let mut host = NativeHost::new(active, Arc::new(DormantAiHost)).unwrap();
        let tls = tls.unwrap_or_else(|| host.tls.clone());
        let peer = Arc::new(peer);
        host.test_transport = Some(Arc::new(move |destination| {
            let mut transport =
                AiHttpTransport::new(vec![destination], resolver.clone(), tls.clone(), 64);
            transport.test_peer = Some(peer.clone());
            transport
        }));
        host
    }

    async fn checked_endpoint(
        scheme: &str,
        answers: &[&str],
    ) -> (Result<Vec<SocketAddr>, TransportError>, usize) {
        let base = format!("{scheme}://model.fixture.invalid:8443/v1");
        let (publisher, mut active) = watch::channel(None);
        publish_endpoint(&publisher, 1, &base);
        let snapshot = active.borrow().clone().expect("fixture config published");
        let resolver = EndpointAnswers {
            addresses: answers
                .iter()
                .map(|ip| SocketAddr::new(ip.parse().expect("fixture address"), 8080))
                .collect(),
            calls: AtomicUsize::new(0),
            release: None,
        };
        let result = match endpoint_destination(&mut active, &snapshot, "fixture") {
            Some(destination) => validate_destination(&destination, &resolver).await,
            None => Err(refused()),
        };
        (result, resolver.calls.load(Ordering::Relaxed))
    }

    #[tokio::test]
    async fn configured_plain_http_admits_only_the_named_private_ranges() {
        let cases = [
            ("9.255.255.255", false),
            ("10.0.0.0", true),
            ("10.255.255.255", true),
            ("11.0.0.0", false),
            ("172.15.255.255", false),
            ("172.16.0.0", true),
            ("172.31.255.255", true),
            ("172.32.0.0", false),
            ("192.167.255.255", false),
            ("192.168.0.0", true),
            ("192.168.255.255", true),
            ("192.169.0.0", false),
            ("100.63.255.255", false),
            ("100.64.0.0", true),
            ("100.127.255.255", true),
            ("100.128.0.0", false),
            ("fbff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", false),
            ("fc00::", true),
            ("fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", true),
            ("fe00::", false),
            ("100.100.100.200", false),
            ("fd00:ec2::254", false),
            ("169.254.10.2", false),
            ("fe80::1", false),
            ("224.1.2.3", false),
            ("ff00::1", false),
            ("0.0.0.0", false),
            ("::", false),
            ("255.255.255.255", false),
            ("127.0.0.1", false),
            ("::1", false),
            ("::ffff:10.1.2.3", true),
            ("::ffff:100.100.100.200", false),
            ("::ffff:169.254.10.2", false),
        ];
        let mut actual = Vec::new();
        for (ip, _) in cases {
            let (result, lookups) = checked_endpoint("http", &[ip]).await;
            actual.push((ip, result.is_ok(), lookups));
        }
        assert_eq!(actual, cases.map(|(ip, allowed)| (ip, allowed, 1)));
    }

    #[tokio::test]
    async fn configured_private_http_drops_ipv6_link_local_before_dial() {
        let (result, lookups) = checked_endpoint("http", &["fe80::1", "10.1.2.3"]).await;
        assert_eq!(result, Ok(vec!["10.1.2.3:8443".parse().unwrap()]));
        assert_eq!(lookups, 1);
        let (result, lookups) = checked_endpoint("http", &["fe80::1"]).await;
        assert_eq!(result, Err(TransportError::Connect(RESOLVE_FAILED.into())));
        assert_eq!(lookups, 1);
    }

    #[tokio::test]
    async fn configured_private_http_refuses_the_entire_mixed_answer_set() {
        for reject in [
            "8.8.8.8",
            "169.254.10.2",
            "fd00:ec2::254",
            "100.100.100.200",
        ] {
            let (result, lookups) = checked_endpoint("http", &["10.1.2.3", reject]).await;
            assert_eq!(
                result,
                Err(TransportError::Other(REFUSED_PEER.into())),
                "{reject}"
            );
            assert_eq!(lookups, 1);
        }
    }

    #[tokio::test]
    async fn configured_https_requires_one_scope_and_refuses_embedded_private_ipv4() {
        for (answer, expected) in [("8.8.8.8", true), ("10.1.2.3", true), ("fd00::1", true)] {
            let (result, lookups) = checked_endpoint("https", &[answer]).await;
            assert_eq!(result.is_ok(), expected, "{answer}: {result:?}");
            assert_eq!(lookups, 1);
        }
        let (mixed, _) = checked_endpoint("https", &["8.8.8.8", "10.1.2.3"]).await;
        assert_eq!(mixed, Err(TransportError::Other(REFUSED_PEER.into())));
        for answer in [
            "fd00:ec2::254",
            "100.100.100.200",
            "64:ff9b::a01:203",
            "64:ff9b::7f00:1",
            "64:ff9b::a9fe:1",
            "64:ff9b::6464:64c8",
            "2002:a01:203::",
            "2002:7f00:1::",
            "2002:a9fe:1::",
            "2002:6464:64c8::",
        ] {
            let (result, lookups) = checked_endpoint("https", &[answer]).await;
            assert_eq!(
                result,
                Err(TransportError::Other(REFUSED_PEER.into())),
                "{answer}"
            );
            assert_eq!(lookups, 1);
        }
    }

    #[tokio::test]
    async fn configured_endpoint_refuses_empty_resolution_without_dialling() {
        let (result, lookups) = checked_endpoint("https", &[]).await;
        assert_eq!(result, Err(TransportError::Connect(RESOLVE_FAILED.into())));
        assert_eq!(lookups, 1);
    }

    #[test]
    fn replacing_an_endpoint_revokes_the_previous_snapshot_grant() {
        let (publisher, mut active) = watch::channel(None);
        publish_endpoint(&publisher, 1, "https://model.fixture.invalid:8443/v1");
        let first = active.borrow().clone().expect("first configuration");
        assert!(endpoint_destination(&mut active, &first, "fixture").is_some());
        publish_endpoint(&publisher, 2, "https://model.fixture.invalid:9443/v1");
        let second = active.borrow().clone().expect("replacement configuration");
        assert!(endpoint_destination(&mut active, &first, "fixture").is_none());
        assert!(endpoint_destination(&mut active, &second, "fixture").is_some());
    }

    #[tokio::test]
    async fn configured_generation_refuses_a_different_origin_before_resolution() {
        let (publisher, active) = watch::channel(None);
        publish_endpoint(&publisher, 1, "https://model.fixture.invalid:8443/v1");
        let snapshot = active.borrow().clone().unwrap();
        let resolver = Arc::new(EndpointAnswers {
            addresses: Vec::new(),
            calls: AtomicUsize::new(0),
            release: None,
        });
        let host = generation_fixture(
            active,
            resolver.clone(),
            |_| panic!("unexpected dial"),
            None,
        );
        for target in [
            "http://model.fixture.invalid:8443/v1",
            "https://other.fixture.invalid:8443/v1",
            "https://model.fixture.invalid:9443/v1",
        ] {
            let result = host
                .send_generation(
                    &snapshot,
                    "fixture",
                    true,
                    generation_request(target.into()),
                )
                .await;
            assert!(matches!(
                result,
                Err(GenerationTransportError::Hop(TransportError::Other(message)))
                    if message == REFUSED_DESTINATION
            ));
        }
        assert_eq!(resolver.calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn replacing_configuration_cancels_generation_while_resolving() {
        let base = "https://model.fixture.invalid:8443/v1";
        let (publisher, active) = watch::channel(None);
        publish_endpoint(&publisher, 1, base);
        let snapshot = active.borrow().clone().unwrap();
        let release = Arc::new(tokio::sync::Notify::new());
        let resolver = Arc::new(EndpointAnswers {
            addresses: vec!["8.8.8.8:8080".parse().unwrap()],
            calls: AtomicUsize::new(0),
            release: Some(release.clone()),
        });
        let host = generation_fixture(
            active,
            resolver.clone(),
            |_| panic!("stale request dialled"),
            None,
        );
        let mut pending =
            host.send_generation(&snapshot, "fixture", true, generation_request(base.into()));
        std::future::poll_fn(|cx| {
            assert!(pending.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert_eq!(resolver.calls.load(Ordering::Relaxed), 1);
        publish_endpoint(&publisher, 2, base);
        release.notify_one();
        assert!(matches!(
            pending.await,
            Err(GenerationTransportError::AuthorityRefused)
        ));
    }

    #[tokio::test]
    async fn configured_private_https_verifies_certificate_before_sending_payload() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        use crate::front_door::tls::{pinned_client_config, server_config};

        let base = "https://model.fixture.invalid:8443/v1";
        let (publisher, active) = watch::channel(None);
        publish_endpoint(&publisher, 1, base);
        let snapshot = active.borrow().clone().unwrap();
        for (name, trusted, allowed) in [
            ("model.fixture.invalid", true, true),
            ("other.fixture.invalid", true, false),
            ("model.fixture.invalid", false, false),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let fixture = rcgen::generate_simple_self_signed(vec![name.into()]).unwrap();
            let cert = fixture.cert.pem();
            let key = fixture.key_pair.serialize_pem();
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(
                server_config(cert.as_bytes(), key.as_bytes()).unwrap(),
            ));
            let resolver = Arc::new(EndpointAnswers {
                addresses: vec!["10.1.2.3:8080".parse().unwrap()],
                calls: AtomicUsize::new(0),
                release: None,
            });
            let host = generation_fixture(
                active.clone(),
                resolver.clone(),
                move |peer| {
                    assert_eq!(peer, "10.1.2.3:8443".parse().unwrap());
                    address
                },
                trusted.then(|| pinned_client_config(cert.as_bytes()).unwrap()),
            );
            let server = tokio::time::timeout(Duration::from_secs(2), async {
                let (socket, _) = listener.accept().await.unwrap();
                let Ok(tls) = acceptor.accept(socket).await else {
                    return false;
                };
                let mut tls = BufReader::new(tls);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert_ne!(tls.read_line(&mut headers).await.unwrap(), 0);
                }
                assert!(headers.starts_with("POST /v1 HTTP/1.1\r\n"));
                assert!(headers.contains("authorization: Bearer fixture-key\r\n"));
                let mut prompt = [0; b"fixture prompt".len()];
                tls.read_exact(&mut prompt).await.unwrap();
                assert_eq!(&prompt, b"fixture prompt");
                tls.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                )
                .await
                .unwrap();
                tls.shutdown().await.unwrap();
                true
            });
            let (result, received) = tokio::join!(
                host.send_generation(&snapshot, "fixture", true, generation_request(base.into())),
                server
            );
            if allowed {
                assert_eq!(
                    result.expect("trusted private endpoint").body.as_ref(),
                    b"ok"
                );
            } else {
                assert!(matches!(
                    result,
                    Err(GenerationTransportError::Hop(TransportError::Connect(message)))
                        if message == crate::ai_transport::TLS_FAILED
                ));
            }
            assert_eq!(received.expect("fixture attempted TLS"), allowed);
            assert_eq!(resolver.calls.load(Ordering::Relaxed), 1);
        }
    }

    #[tokio::test]
    async fn native_embedding_host_runs_only_configured_local_readiness_commands() {
        use std::os::unix::fs::PermissionsExt;

        let bin = tempfile::tempdir().unwrap();
        for name in ["lms", "ollama"] {
            let executable = bin.path().join(name);
            std::fs::write(
                &executable,
                "#!/bin/sh\nset -eu\ntest -z \"${DATABASE_URL-}\"\nprintf '%s\\n' \"$*\" \"${OLLAMA_HOST-}\"\n",
            )
            .unwrap();
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let (publisher, config) = watch::channel(None);
        let rejected = AtomicBool::new(false);
        let publish = |revision, base, model| {
            publish_ai_config(
                Some(active_state(
                    revision,
                    json!({
                        (embedding_keys::AI_API_BASE): base,
                        (embedding_keys::AI_DIM): 2,
                        (embedding_keys::AI_MODEL): model,
                    }),
                )),
                "fixture",
                &publisher,
                &rejected,
            );
        };
        let mut host = NativeHost::new(config, Arc::new(DormantAiHost)).unwrap();
        host.search_path = Some(bin.path().as_os_str().to_owned());
        let command_timeout = Duration::from_secs(5);
        let model = "text-embedding-fixture@q8_0";
        publish(
            1,
            "http://127.0.0.1:1234/v1",
            "local:lm-studio/text-embedding-fixture@q8_0",
        );
        assert_eq!(host.which("lms").unwrap(), bin.path().join("lms"));
        for (args, expected) in [
            (&["lms", "server", "status"][..], "server status"),
            (&["lms", "server", "start"][..], "server start"),
            (&["lms", "ps"][..], "ps"),
            (
                &["lms", "load", model, "-y"][..],
                "load text-embedding-fixture@q8_0 -y",
            ),
        ] {
            let output = host.run(args, command_timeout).await.unwrap();
            assert_eq!(output.code, Some(0));
            assert_eq!(output.stdout.trim(), expected);
        }
        for args in [
            &["lms", "load", "--help", "-y"][..],
            &["lms", "load", "text-embedding-retired@q8_0", "-y"][..],
            &["lms", "server", "stop"][..],
            &["ollama", "pull", model][..],
        ] {
            assert!(host.run(args, command_timeout).await.is_err());
        }

        publish(2, "http://127.0.0.1:1234/v1", "embedding-without-a-load-id");
        let fallback = "qwen/qwen3-embedding-0.6b@q8_0";
        let loaded = host
            .run(&["lms", "load", fallback, "-y"], command_timeout)
            .await
            .unwrap();
        assert_eq!(loaded.code, Some(0));
        assert_eq!(loaded.stdout.trim(), format!("load {fallback} -y"));
        assert!(
            host.run(&["lms", "load", model, "-y"], command_timeout)
                .await
                .is_err()
        );

        publish(
            3,
            "http://127.0.0.1:11434/v1",
            "local:ollama/text-embedding-fixture@q8_0",
        );
        let pulled = host
            .run(&["ollama", "pull", model], command_timeout)
            .await
            .unwrap();
        assert_eq!(pulled.code, Some(0));
        assert_eq!(
            pulled.stdout.trim(),
            "pull text-embedding-fixture@q8_0\nhttp://127.0.0.1:11434"
        );
        assert!(
            host.run(&["ollama", "pull", "unconfigured"], command_timeout)
                .await
                .is_err()
        );
        assert!(
            host.run(&["lms", "server", "start"], command_timeout)
                .await
                .is_err()
        );

        publish(4, "https://example.invalid:11434/v1", model);
        assert!(
            host.run(&["ollama", "pull", model], command_timeout)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn native_host_runs_only_the_exact_antigravity_probes() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let owned = tempfile::tempdir().unwrap();
        let root = owned.path().canonicalize().unwrap();
        for directory in ["bin", "versions", "decoy"] {
            std::fs::create_dir(root.join(directory)).unwrap();
        }
        let script = |path: &Path, body: &str| {
            std::fs::write(path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        let installed = root.join("versions/agy-1");
        script(
            &installed,
            "test -z \"${DATABASE_URL-}\"\nprintf '%s|' \"$PWD\" \"${GOBBY_HOOKS_DISABLED-}\" \"$@\"",
        );
        let link = root.join("bin/agy");
        symlink(&installed, &link).unwrap();
        let decoy = root.join("decoy/agy");
        script(&decoy, "printf decoy");

        // No AI configuration is active: the probes do not depend on an embedding endpoint.
        let (_publisher, config) = watch::channel(None);
        let mut host = NativeHost::new(config, Arc::new(DormantAiHost)).unwrap();
        host.search_path = Some(root.join("bin").into_os_string());
        let [agy, link, decoy] = [&installed, &link, &decoy].map(|path| path.to_str().unwrap());
        let limit = Duration::from_secs(5);
        for (args, stdout) in [
            (&[agy, "--version"][..], "/|1|--version|"),
            (
                &[agy, "-p", "/usage", "--output-format", "json"][..],
                "/|1|-p|/usage|--output-format|json|",
            ),
        ] {
            assert_eq!(
                host.run(args, limit).await,
                Ok(CommandOutput {
                    code: Some(0),
                    stdout: stdout.into(),
                    stderr: String::new(),
                })
            );
        }

        for args in [
            &["agy", "--version"][..],
            &["agy", "-p", "/usage", "--output-format", "json"][..],
            &[link, "--version"][..],
            &[decoy, "--version"][..],
            &[agy][..],
            &[agy, "--version", "--verbose"][..],
            &[agy, "-p", "hello", "--output-format", "json"][..],
            &[agy, "-p", "/usage"][..],
            &[agy, "-p", "/usage", "--output-format", "json", "--yolo"][..],
        ] {
            assert_eq!(host.run(args, limit).await, Err(command_refused()));
        }

        script(&installed, "exec /bin/sleep 30");
        assert_eq!(
            host.run(&[agy, "--version"], Duration::from_millis(200))
                .await,
            Err(CommandError::Timeout)
        );
        script(&installed, "exec /usr/bin/head -c 70000 /dev/zero");
        let flooded = host.run(&[agy, "--version"], limit).await;
        assert!(
            flooded.is_err_and(|error| error != command_refused()),
            "an admitted probe's output past the cap is dropped"
        );
    }
}
