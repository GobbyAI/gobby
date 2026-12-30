//! Dormant HTTP(S) transport for the AI host seam.
//!
//! Every request must name an origin the caller granted. Each resolved peer must sit inside
//! that grant's scope before anything is dialed. The connection lives inside the request's own
//! future: there is no pool and no spawned task, so dropping the request or calling
//! [`AiHttpTransport::close`] closes the socket. Redirects are returned, never followed.
//! Diagnostics are fixed strings that never carry the URL, headers or body.

use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::header::HOST;
use axum::http::{HeaderValue, Request, Uri};
use bytes::Bytes;
use gobby_ai::host::{HostRequest, HostResponse, TransportError};
use gobby_core::route_family::BoxFut;
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

pub const REFUSED_DESTINATION: &str = "AI transport destination is not authorized";
pub const REFUSED_PEER: &str = "AI transport peer is outside the destination scope";
pub const RESOLVE_FAILED: &str = "AI transport name resolution failed";
pub const CONNECT_FAILED: &str = "AI transport connection failed";
pub const TLS_FAILED: &str = "AI transport TLS handshake failed";
pub const PROTOCOL_FAILED: &str = "AI transport protocol error";
pub const RESPONSE_TOO_LARGE: &str = "AI transport response exceeds the size limit";
pub const TRANSPORT_CLOSED: &str = "AI transport is closed";
pub const TIMEOUT_OUT_OF_RANGE: &str = "AI transport timeout is out of range";

/// Which peers a granted origin may resolve to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerScope {
    /// Every resolved address is a loopback address.
    Loopback,
    /// Every resolved address is globally routable unicast.
    Public,
    /// Every resolved address belongs to an approved private range.
    Private,
    /// HTTPS can use either private or public peers, but cannot mix the two.
    ConfiguredHttps,
}

/// One granted origin: scheme, host and port, with the peer scope it resolves within.
#[derive(Clone, Debug)]
pub struct Destination {
    origin: Origin,
    peers: PeerScope,
    plaintext_warning: Option<Arc<AtomicBool>>,
}

impl Destination {
    /// `None` unless `base` is an HTTP(S) URL with a plain ASCII host or IP literal and no
    /// userinfo.
    pub fn new(base: &str, peers: PeerScope) -> Option<Self> {
        Some(Self {
            origin: Origin::parse(&base.parse().ok()?)?,
            peers,
            plaintext_warning: None,
        })
    }

    /// An exact origin declared in an operator-managed model configuration.
    pub(crate) fn configured_model(base: &str) -> Option<Self> {
        let origin = Origin::parse(&base.parse().ok()?)?;
        let loopback = match &origin.host {
            Host::Ip(ip) => ip.to_canonical().is_loopback(),
            Host::Name(name) => name == "localhost",
        };
        let peers = if loopback {
            PeerScope::Loopback
        } else if origin.https {
            PeerScope::ConfiguredHttps
        } else {
            PeerScope::Private
        };
        Some(Self {
            origin,
            peers,
            plaintext_warning: None,
        })
    }

    pub(crate) fn is_private_http(&self) -> bool {
        !self.origin.https && self.peers == PeerScope::Private
    }

    pub(crate) fn set_plaintext_warning(&mut self, warning: Arc<AtomicBool>) {
        self.plaintext_warning = Some(warning);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Origin {
    https: bool,
    host: Host,
    port: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Host {
    Ip(IpAddr),
    Name(String),
}

impl Origin {
    /// Accepts a conservative subset so this parser and the WHATWG parser that projects public
    /// rows cannot read one string as two hosts.
    fn parse(uri: &Uri) -> Option<Self> {
        let scheme = uri.scheme_str()?;
        let https = if scheme.eq_ignore_ascii_case("https") {
            true
        } else if scheme.eq_ignore_ascii_case("http") {
            false
        } else {
            return None;
        };
        let authority = uri.authority()?;
        if authority.as_str().contains('@') {
            return None;
        }
        let raw = authority.host();
        let host = if let Some(inner) = raw.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
            Host::Ip(IpAddr::V6(inner.parse::<Ipv6Addr>().ok()?))
        } else if let Ok(ip) = raw.parse::<Ipv4Addr>() {
            Host::Ip(IpAddr::V4(ip))
        } else {
            let name = raw.to_ascii_lowercase();
            let plain = name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-');
            // WHATWG reads a host whose last label is numeric as IPv4 (`127.1`, `0x7f.1`).
            let last = name.strip_suffix('.').unwrap_or(&name).rsplit('.').next();
            let numeric = last.is_some_and(|label| {
                label.starts_with("0x") || label.bytes().all(|b| b.is_ascii_digit())
            });
            if name.is_empty() || !plain || numeric {
                return None;
            }
            Host::Name(name)
        };
        // `port_u16` reads an empty or malformed port as absent, so the text after the host is
        // checked directly: no port, or a decimal port from 1 to 65535.
        let port = match authority.as_str().strip_prefix(raw)? {
            "" => default_port(https),
            rest => {
                let digits = rest.strip_prefix(':')?;
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                digits.parse::<u16>().ok().filter(|port| *port != 0)?
            }
        };
        Some(Self { https, host, port })
    }

    /// The authority as sent in `Host`, omitting the scheme's default port.
    fn host_header(&self) -> String {
        let host = match &self.host {
            Host::Ip(IpAddr::V6(ip)) => format!("[{ip}]"),
            Host::Ip(ip) => ip.to_string(),
            Host::Name(name) => name.clone(),
        };
        if self.port == default_port(self.https) {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }
}

fn default_port(https: bool) -> u16 {
    if https { 443 } else { 80 }
}

/// Whether `ip` lies inside `scope`. IPv4-mapped IPv6 addresses classify as their IPv4 form.
///
/// Public is global unicast only: an IPv4 address must be global and not multicast, and an
/// IPv6 address must also sit in the global unicast block `2000::/3`, which excludes the
/// IPv4-compatible, NAT64 and other forms that embed an IPv4 address outside it.
pub fn peer_in_scope(scope: PeerScope, ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    if ip == IpAddr::V4(Ipv4Addr::new(100, 100, 100, 200))
        || ip == IpAddr::V6(Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254))
    {
        return false;
    }
    match scope {
        PeerScope::Loopback => ip.is_loopback(),
        PeerScope::Public => match ip {
            IpAddr::V4(v4) => v4_global(v4) && !v4.is_multicast(),
            IpAddr::V6(v6) => v6.segments()[0] & 0xe000 == 0x2000 && is_global(ip),
        },
        PeerScope::Private => match ip {
            IpAddr::V4(v4) => v4.is_private() || in_v4_network(v4, V4_SHARED),
            IpAddr::V6(v6) => v6.is_unique_local(),
        },
        PeerScope::ConfiguredHttps => {
            peer_in_scope(PeerScope::Private, ip) || peer_in_scope(PeerScope::Public, ip)
        }
    }
}

/// Looks up a destination host; tests substitute a fixed answer.
pub trait Resolve: Send + Sync {
    fn resolve<'a>(&'a self, host: &'a str, port: u16) -> BoxFut<'a, io::Result<Vec<SocketAddr>>>;
}

/// The operating system resolver.
pub struct SystemResolver;

impl Resolve for SystemResolver {
    fn resolve<'a>(&'a self, host: &'a str, port: u16) -> BoxFut<'a, io::Result<Vec<SocketAddr>>> {
        Box::pin(async move { Ok(tokio::net::lookup_host((host, port)).await?.collect()) })
    }
}

pub(crate) async fn validate_destination(
    destination: &Destination,
    resolver: &dyn Resolve,
) -> Result<Vec<SocketAddr>, TransportError> {
    let origin = &destination.origin;
    let mut peers = match &origin.host {
        Host::Ip(ip) => vec![SocketAddr::new(*ip, origin.port)],
        Host::Name(name) => {
            let mut answers = resolver
                .resolve(name, origin.port)
                .await
                .map_err(|_| connect(RESOLVE_FAILED))?;
            for answer in &mut answers {
                answer.set_port(origin.port);
            }
            answers
        }
    };
    // A hostname may resolve to multiple addresses within one scope. Choose the
    // private scope if present, then still require every other peer to belong to it.
    let scope = match destination.peers {
        PeerScope::ConfiguredHttps
            if peers
                .iter()
                .any(|peer| peer_in_scope(PeerScope::Private, peer.ip())) =>
        {
            PeerScope::Private
        }
        PeerScope::ConfiguredHttps => PeerScope::Public,
        scope => scope,
    };
    if scope == PeerScope::Private && matches!(&origin.host, Host::Name(_)) {
        peers.retain(|peer| !matches!(peer.ip(), IpAddr::V6(ip) if ip.is_unicast_link_local()));
    }
    if peers.is_empty() {
        return Err(connect(RESOLVE_FAILED));
    }
    if !peers.iter().all(|peer| peer_in_scope(scope, peer.ip())) {
        return Err(other(REFUSED_PEER));
    }
    Ok(peers)
}

/// Check the configured origin for this CLI start. The CLI would otherwise resolve its
/// own HTTP peer, so give it a checked literal. HTTPS keeps the configured TLS name.
pub(crate) async fn configured_model_cli_base(base: &str) -> Result<String, TransportError> {
    let mut destination =
        Destination::configured_model(base).ok_or_else(|| other(REFUSED_DESTINATION))?;
    let named_http = !destination.origin.https && matches!(&destination.origin.host, Host::Name(_));
    if named_http
        && matches!(&destination.origin.host, Host::Name(name) if gobby_core::loopback::is_localhost(name))
    {
        destination.origin.host = Host::Ip(gobby_core::loopback::LOCALHOST_DIAL_ADDR);
    }
    let peers = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        validate_destination(&destination, &SystemResolver),
    )
    .await
    .map_err(|_| connect(RESOLVE_FAILED))??;
    if !named_http {
        return Ok(base.to_owned());
    }
    let peer = peers
        .iter()
        .find(|peer| peer.ip().to_canonical().is_ipv4())
        .or_else(|| peers.first())
        .ok_or_else(|| connect(RESOLVE_FAILED))?;
    let uri: Uri = base.parse().map_err(|_| other(REFUSED_DESTINATION))?;
    let mut parts = uri.into_parts();
    let literal = SocketAddr::new(peer.ip().to_canonical(), peer.port());
    parts.authority = Some(
        literal
            .to_string()
            .parse()
            .map_err(|_| other(REFUSED_PEER))?,
    );
    Uri::from_parts(parts)
        .map(|uri| uri.to_string())
        .map_err(|_| other(REFUSED_DESTINATION))
}

/// The granted, closable HTTP/1.1 transport.
pub struct AiHttpTransport {
    destinations: Vec<Destination>,
    resolver: Arc<dyn Resolve>,
    tls: TlsConnector,
    max_body: usize,
    closed: watch::Sender<bool>,
    #[cfg(test)]
    pub(crate) test_peer: Option<Arc<dyn Fn(SocketAddr) -> SocketAddr + Send + Sync>>,
}

impl AiHttpTransport {
    /// `max_body` bounds each response body in bytes; the caller supplies it from its
    /// configuration. The TLS configuration is the caller's trust decision; the transport
    /// only replaces its ALPN list, because it speaks HTTP/1.1 alone.
    pub fn new(
        destinations: Vec<Destination>,
        resolver: Arc<dyn Resolve>,
        mut tls: ClientConfig,
        max_body: usize,
    ) -> Self {
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        Self {
            destinations,
            resolver,
            tls: TlsConnector::from(Arc::new(tls)),
            max_body,
            closed: watch::Sender::new(false),
            #[cfg(test)]
            test_peer: None,
        }
    }

    /// Sends one request and follows no redirect.
    pub fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        let mut closed = self.closed.subscribe();
        Box::pin(async move {
            if *closed.borrow_and_update() {
                return Err(other(TRANSPORT_CLOSED));
            }
            tokio::select! {
                result = self.exchange(request) => result,
                _ = closed.wait_for(|closed| *closed) => Err(other(TRANSPORT_CLOSED)),
            }
        })
    }

    /// Ends every request in flight and refuses every later one.
    pub fn close(&self) {
        self.closed.send_replace(true);
    }

    async fn exchange(&self, request: HostRequest) -> Result<HostResponse, TransportError> {
        let uri: Uri = request
            .url
            .parse()
            .map_err(|_| other(REFUSED_DESTINATION))?;
        let origin = Origin::parse(&uri).ok_or_else(|| other(REFUSED_DESTINATION))?;
        let destination = self
            .destinations
            .iter()
            .find(|granted| granted.origin == origin)
            .ok_or_else(|| other(REFUSED_DESTINATION))?;
        let path = uri.path_and_query().map_or("/", |path| path.as_str());
        let mut outbound = Request::builder()
            .method(request.method)
            .uri(path)
            .body(Full::new(request.body))
            .map_err(|_| other(PROTOCOL_FAILED))?;
        *outbound.headers_mut() = request.headers;
        let host =
            HeaderValue::from_str(&origin.host_header()).map_err(|_| other(PROTOCOL_FAILED))?;
        outbound.headers_mut().insert(HOST, host);

        let read = request.timeouts.read;
        // Both budgets are proven representable before anything resolves or dials.
        after(read)?;
        let connect_by = after(request.timeouts.connect)?;
        let stream = deadline(connect_by, self.connect(destination)).await?;
        // The read budget starts once the connection, TLS included, is established.
        if origin.https {
            let name = match &origin.host {
                Host::Ip(ip) => ServerName::IpAddress((*ip).into()),
                Host::Name(name) => {
                    ServerName::try_from(name.clone()).map_err(|_| connect(TLS_FAILED))?
                }
            };
            let tls = deadline(connect_by, async {
                self.tls
                    .connect(name, stream)
                    .await
                    .map_err(|_| connect(TLS_FAILED))
            })
            .await?;
            deadline(after(read)?, http1(tls, outbound, self.max_body)).await
        } else {
            deadline(after(read)?, http1(stream, outbound, self.max_body)).await
        }
    }

    async fn connect(&self, destination: &Destination) -> Result<TcpStream, TransportError> {
        let peers = validate_destination(destination, self.resolver.as_ref()).await?;
        if let Some(warned) = &destination.plaintext_warning
            && !warned.swap(true, Ordering::Relaxed)
        {
            tracing::warn!("Configured private model endpoint uses plaintext HTTP");
        }
        for peer in peers {
            #[cfg(test)]
            let peer = self.test_peer.as_ref().map_or(peer, |select| select(peer));
            if let Ok(stream) = TcpStream::connect(peer).await {
                return Ok(stream);
            }
        }
        Err(connect(CONNECT_FAILED))
    }
}

/// Runs one HTTP/1.1 exchange on `io`, driving the connection inside this future.
pub(crate) async fn http1<S>(
    io: S,
    request: Request<Full<Bytes>>,
    max_body: usize,
) -> Result<HostResponse, TransportError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(io))
        .await
        .map_err(|_| other(PROTOCOL_FAILED))?;
    let exchange = async move {
        let response = sender
            .send_request(request)
            .await
            .map_err(|_| other(PROTOCOL_FAILED))?;
        let (parts, body) = response.into_parts();
        let body = Limited::new(body, max_body)
            .collect()
            .await
            .map_err(|error| {
                if error.downcast_ref::<LengthLimitError>().is_some() {
                    other(RESPONSE_TOO_LARGE)
                } else {
                    other(PROTOCOL_FAILED)
                }
            })?
            .to_bytes();
        Ok(HostResponse {
            status: parts.status,
            headers: parts.headers,
            body,
        })
    };
    let mut exchange = pin!(exchange);
    let mut connection = pin!(connection);
    // The connection can finish (for example on `Connection: close`) while the body is still
    // buffered for the exchange, so its end only stops it from being polled.
    tokio::select! {
        result = &mut exchange => return result,
        _ = &mut connection => {}
    }
    exchange.await
}

/// The instant `budget` from now, refused when it cannot be represented.
fn after(budget: std::time::Duration) -> Result<Instant, TransportError> {
    Instant::now()
        .checked_add(budget)
        .ok_or_else(|| other(TIMEOUT_OUT_OF_RANGE))
}

async fn deadline<T>(
    by: Instant,
    work: impl Future<Output = Result<T, TransportError>>,
) -> Result<T, TransportError> {
    timeout_at(by, work)
        .await
        .unwrap_or(Err(TransportError::Timeout))
}

fn other(message: &str) -> TransportError {
    TransportError::Other(message.to_owned())
}

fn connect(message: &str) -> TransportError {
    TransportError::Connect(message.to_owned())
}

// Python `ipaddress.is_global`, mirrored from the webhook transport's classifier in gobby-core,
// which this crate cannot reach without a new feature dependency.
const V4_PRIVATE: [(Ipv4Addr, u8); 14] = [
    (Ipv4Addr::new(0, 0, 0, 0), 8),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 0, 0, 0), 24),
    (Ipv4Addr::new(192, 0, 0, 170), 31),
    (Ipv4Addr::new(192, 0, 2, 0), 24),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(198, 18, 0, 0), 15),
    (Ipv4Addr::new(198, 51, 100, 0), 24),
    (Ipv4Addr::new(203, 0, 113, 0), 24),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
    (Ipv4Addr::new(255, 255, 255, 255), 32),
];
const V4_EXCEPTIONS: [(Ipv4Addr, u8); 2] = [
    (Ipv4Addr::new(192, 0, 0, 9), 32),
    (Ipv4Addr::new(192, 0, 0, 10), 32),
];
const V4_SHARED: (Ipv4Addr, u8) = (Ipv4Addr::new(100, 64, 0, 0), 10);
const V6_PRIVATE: [(Ipv6Addr, u8); 11] = [
    (Ipv6Addr::LOCALHOST, 128),
    (Ipv6Addr::UNSPECIFIED, 128),
    (Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0, 0), 96),
    (Ipv6Addr::new(0x64, 0xff9b, 1, 0, 0, 0, 0, 0), 48),
    (Ipv6Addr::new(0x100, 0, 0, 0, 0, 0, 0, 0), 64),
    (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 23),
    (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 0), 16),
    (Ipv6Addr::new(0x3fff, 0, 0, 0, 0, 0, 0, 0), 20),
    (Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 0), 7),
    (Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10),
];
const V6_EXCEPTIONS: [(Ipv6Addr, u8); 6] = [
    (Ipv6Addr::new(0x2001, 1, 0, 0, 0, 0, 0, 1), 128),
    (Ipv6Addr::new(0x2001, 1, 0, 0, 0, 0, 0, 2), 128),
    (Ipv6Addr::new(0x2001, 3, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x2001, 4, 0x112, 0, 0, 0, 0, 0), 48),
    (Ipv6Addr::new(0x2001, 0x20, 0, 0, 0, 0, 0, 0), 28),
    (Ipv6Addr::new(0x2001, 0x30, 0, 0, 0, 0, 0, 0), 28),
];

fn is_global(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => v4_global(ip),
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(mapped) => v4_global(mapped),
            None => {
                let bits = u128::from(ip);
                let within = |&(net, prefix): &(Ipv6Addr, u8)| {
                    let mask = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
                    bits & mask == u128::from(net)
                };
                !(V6_PRIVATE.iter().any(within) && !V6_EXCEPTIONS.iter().any(within))
            }
        },
    }
}

fn in_v4_network(ip: Ipv4Addr, (net, prefix): (Ipv4Addr, u8)) -> bool {
    let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
    u32::from(ip) & mask == u32::from(net)
}

fn v4_global(ip: Ipv4Addr) -> bool {
    let within = |&network: &(Ipv4Addr, u8)| in_v4_network(ip, network);
    let private = V4_PRIVATE.iter().any(within) && !V4_EXCEPTIONS.iter().any(within);
    !within(&V4_SHARED) && !private
}
