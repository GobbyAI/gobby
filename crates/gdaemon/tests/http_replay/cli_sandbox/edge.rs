//! The provider edge a sealed CLI child is routed through, as the Python sandbox routes it.
//!
//! A CLI verb that calls a language model or an embedding provider reaches it only through an
//! edge: the child's proxy variables name the edge, its trust-root variables name the edge's test
//! authority, and its loopback hosts (the daemon it is bound to and the test hub) stay direct.
//!
//! A replay scripts no provider reply, so a sealed run that names no edge of its own routes its
//! child through a [`ClosedEdge`]: a loopback listener the run owns that logs the host of every
//! proxied request and refuses it. A child that reached any provider host fails its case closed.
//! The child reaches either edge through a [`ChildRelay`] of its own, so a host the run's daemon
//! asked the same edge for while the child ran is never the child's.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// The hosts a routed child reaches directly, as the Python sandbox's `NO_PROXY` names them.
const LOOPBACK_HOSTS: &str = "127.0.0.1,localhost,::1";
/// The proxy variables, in both spellings the provider SDKs and the standard library read.
const PROXY_VARIABLES: [&str; 4] = ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"];
/// The loopback exemption, in both spellings.
const NO_PROXY_VARIABLES: [&str; 2] = ["NO_PROXY", "no_proxy"];
/// The trust root, as OpenSSL, httpx and requests read it.
const TRUST_VARIABLES: [&str; 2] = ["SSL_CERT_FILE", "REQUESTS_CA_BUNDLE"];
/// The closed edge's test authority under the sandbox root, outside the home and the cwd.
const CLOSED_EDGE_CA: &str = "edge-ca.pem";
const CLOSED_EDGE_CA_NAME: &str = "gobby replay closed provider edge test authority";
const CLOSED_EDGE_REFUSAL: &[u8] =
    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const ACCEPT_POLL: Duration = Duration::from_millis(10);
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// The longest first request line the relay reads before it forwards, as the Python relay's.
const MAX_HEAD_LINE_BYTES: u64 = 65_536;

/// An HTTPS CONNECT edge a sealed CLI child's provider calls go through.
pub(in super::super) struct CliEdge {
    /// The edge's loopback CONNECT proxy.
    pub(in super::super) proxy: SocketAddr,
    /// The PEM file of the test authority whose leaves the edge serves.
    pub(in super::super) ca_file: PathBuf,
    unscripted_hosts: Arc<Mutex<Vec<String>>>,
    case: Mutex<()>,
}

impl CliEdge {
    /// The proxy appends hosts to this log before refusing unscripted requests.
    pub(in super::super) fn new(
        proxy: SocketAddr,
        ca_file: PathBuf,
        unscripted_hosts: Arc<Mutex<Vec<String>>>,
    ) -> Self {
        Self {
            proxy,
            ca_file,
            unscripted_hosts,
            case: Mutex::new(()),
        }
    }

    /// Run one CLI case at a time through this edge and preserve earlier hits for its owner.
    pub(in super::super) fn start_case(
        &self,
    ) -> Result<(std::sync::MutexGuard<'_, ()>, usize), &'static str> {
        let case = self
            .case
            .lock()
            .map_err(|_| "provider edge case lock poisoned")?;
        let earlier = self
            .unscripted_hosts
            .lock()
            .map_err(|_| "provider edge host log poisoned")?
            .len();
        Ok((case, earlier))
    }

    pub(in super::super) fn unscripted_since(
        &self,
        earlier: usize,
    ) -> Result<Vec<String>, &'static str> {
        let mut reached = self
            .unscripted_hosts
            .lock()
            .map_err(|_| "provider edge host log poisoned")?
            .get(earlier..)
            .ok_or("provider edge host log was cleared during a case")?
            .to_vec();
        reached.sort_unstable();
        reached.dedup();
        Ok(reached)
    }
}

/// The variables that route a sealed CLI child through `edge`, with loopback kept direct.
pub(in super::super) fn edge_env(edge: &CliEdge) -> Vec<(&'static str, String)> {
    let proxy = format!("http://{}", edge.proxy);
    let ca_file = edge.ca_file.to_string_lossy().into_owned();
    let proxies = PROXY_VARIABLES.map(|name| (name, proxy.clone()));
    let exempt = NO_PROXY_VARIABLES.map(|name| (name, LOOPBACK_HOSTS.to_owned()));
    let trust = TRUST_VARIABLES.map(|name| (name, ca_file.clone()));
    proxies.into_iter().chain(exempt).chain(trust).collect()
}

/// A loopback edge that answers no provider: it logs each proxied request's host and refuses it.
pub(in super::super) struct ClosedEdge {
    edge: CliEdge,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ClosedEdge {
    /// Write a throwaway test authority under `root` and bind the edge on loopback. The authority
    /// is a real PEM file, so a child whose HTTP client loads its trust root at construction
    /// still starts.
    pub(in super::super) fn start(root: &Path) -> Result<Self, String> {
        let ca_file = root.join(CLOSED_EDGE_CA);
        std::fs::write(&ca_file, test_authority()?)
            .map_err(|error| format!("the closed provider edge's test authority: {error}"))?;
        let listener = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.set_nonblocking(true).map(|()| listener))
            .map_err(|error| format!("the closed provider edge's listener: {error}"))?;
        let proxy = listener
            .local_addr()
            .map_err(|error| format!("the closed provider edge's address: {error}"))?;
        let hosts = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (logged, stopping) = (Arc::clone(&hosts), Arc::clone(&stop));
        let thread = std::thread::spawn(move || {
            while !stopping.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => refuse(&stream, &logged),
                    Err(_) => std::thread::sleep(ACCEPT_POLL),
                }
            }
        });
        Ok(Self {
            edge: CliEdge::new(proxy, ca_file, hosts),
            stop,
            thread: Some(thread),
        })
    }

    /// The edge a child is routed through.
    pub(in super::super) fn edge(&self) -> &CliEdge {
        &self.edge
    }

    fn halt(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for ClosedEdge {
    fn drop(&mut self) {
        self.halt();
    }
}

/// A loopback relay one sealed child reaches its edge through, as the Python sandbox's
/// `ChildEdgeRelay` (`tests/contracts/cli_edge_relay.py`).
///
/// The run's edge is shared, and the daemon the child is bound to may send its own provider
/// requests through it while the child runs, so the edge's log alone cannot say whose a host is.
/// The relay logs the host of each request line the child sends it, then forwards the bytes it
/// read and pipes the connection both ways to the edge unchanged. A case blames its child only for
/// an edge host the child's relay also logged.
pub(in super::super) struct ChildRelay {
    edge: CliEdge,
    hosts: Arc<Mutex<Vec<String>>>,
    streams: Arc<Mutex<Vec<TcpStream>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ChildRelay {
    /// Bind the relay on loopback in front of `upstream`; the child trusts `upstream`'s authority.
    pub(in super::super) fn start(upstream: &CliEdge) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.set_nonblocking(true).map(|()| listener))
            .map_err(|error| format!("the child's provider edge relay listener: {error}"))?;
        let proxy = listener
            .local_addr()
            .map_err(|error| format!("the child's provider edge relay address: {error}"))?;
        let hosts = Arc::new(Mutex::new(Vec::new()));
        let streams = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let target = upstream.proxy;
        let (logged, open, stopping) =
            (Arc::clone(&hosts), Arc::clone(&streams), Arc::clone(&stop));
        let thread = std::thread::spawn(move || {
            while !stopping.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let (logged, open) = (Arc::clone(&logged), Arc::clone(&open));
                        std::thread::spawn(move || relay(stream, target, &logged, &open));
                    }
                    Err(_) => std::thread::sleep(ACCEPT_POLL),
                }
            }
        });
        Ok(Self {
            edge: CliEdge::new(proxy, upstream.ca_file.clone(), Arc::clone(&hosts)),
            hosts,
            streams,
            stop,
            thread: Some(thread),
        })
    }

    /// The edge the child's variables name: the relay, with the upstream edge's authority.
    pub(in super::super) fn edge(&self) -> &CliEdge {
        &self.edge
    }

    /// Every host the child's request lines named, in arrival order.
    pub(in super::super) fn hosts(&self) -> Result<Vec<String>, &'static str> {
        Ok(self
            .hosts
            .lock()
            .map_err(|_| "provider edge relay host log poisoned")?
            .clone())
    }
}

impl Drop for ChildRelay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Ok(streams) = self.streams.lock() {
            for stream in streams.iter() {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        }
    }
}

/// Log the host of the connection's first line, then pipe the connection to the edge at `target`.
fn relay(
    stream: TcpStream,
    target: SocketAddr,
    hosts: &Mutex<Vec<String>>,
    streams: &Mutex<Vec<TcpStream>>,
) {
    let _ = stream.set_nonblocking(false);
    let mut reader = BufReader::new(&stream);
    let mut head = Vec::new();
    let read = (&mut reader)
        .take(MAX_HEAD_LINE_BYTES)
        .read_until(b'\n', &mut head);
    if !read.is_ok_and(|read| read > 0) {
        return;
    }
    if let Ok(mut logged) = hosts.lock() {
        logged.push(proxied_host(String::from_utf8_lossy(&head).trim_end()));
    }
    let Ok(mut upstream) = TcpStream::connect(target) else {
        return;
    };
    if let Ok(mut open) = streams.lock() {
        open.extend(
            [stream.try_clone(), upstream.try_clone()]
                .into_iter()
                .flatten(),
        );
    }
    if upstream.write_all(&head).is_err() || upstream.write_all(reader.buffer()).is_err() {
        return;
    }
    let (Ok(mut from_edge), Ok(mut to_child)) = (upstream.try_clone(), stream.try_clone()) else {
        return;
    };
    let back = std::thread::spawn(move || {
        let _ = std::io::copy(&mut from_edge, &mut to_child);
        let _ = to_child.shutdown(std::net::Shutdown::Write);
    });
    let mut child = &stream;
    let _ = std::io::copy(&mut child, &mut upstream);
    let _ = upstream.shutdown(std::net::Shutdown::Write);
    let _ = back.join();
}

/// A self-signed authority's certificate, PEM encoded. No leaf is ever issued under it.
fn test_authority() -> Result<String, String> {
    let fail = |error: rcgen::Error| format!("the closed provider edge's test authority: {error}");
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).map_err(fail)?;
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, CLOSED_EDGE_CA_NAME);
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(fail)?;
    Ok(params.self_signed(&key).map_err(fail)?.pem())
}

/// Log the host a proxied request names, read the rest of its head, and refuse it.
fn refuse(stream: &TcpStream, hosts: &Mutex<Vec<String>>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    if reader.read_line(&mut head).is_ok_and(|read| read > 0) {
        if let Ok(mut logged) = hosts.lock() {
            logged.push(proxied_host(head.trim_end()));
        }
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
            line.clear();
        }
    }
    let mut sink = stream;
    let _ = sink.write_all(CLOSED_EDGE_REFUSAL);
}

/// The host of a proxy request line: a CONNECT `host:port` or an absolute-URI target. A target
/// that names neither is logged by its method alone, never by its raw target.
fn proxied_host(request_line: &str) -> String {
    let mut words = request_line.split(' ');
    let method = words.next().unwrap_or_default();
    let target = words.next().unwrap_or_default();
    let authority = match target.split_once("://") {
        Some((_, rest)) => rest.split(['/', '?', '#']).next().unwrap_or_default(),
        None if method == "CONNECT" => target,
        None => return format!("<{method} with no host>"),
    };
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = match authority.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or_default(),
        None => authority.split(':').next().unwrap_or_default(),
    };
    host.to_owned()
}
