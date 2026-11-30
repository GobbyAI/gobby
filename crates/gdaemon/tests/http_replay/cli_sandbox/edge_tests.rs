//! A sealed CLI child reaches providers only through a provider edge, as the Python sandbox's.
//!
//! The probes are venv-interpreter scripts standing in for the gobby entry point. Each checks for
//! a proxy first and exits before any connection when it has none, so no probe ever reaches a
//! real network. They print the edge variable names they see, never a value. The edge and the
//! daemon here are loopback listeners owned by the test: the edge refuses every CONNECT and logs
//! its request line, and the daemon answers every request `ok`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::{Value, json};

use super::super::DriverError;
use super::super::PROBE_RUN_DATABASE_URL;
use super::super::cli_observe::{run_sealed_through, run_sealed_with_database};
use super::super::corpus::{Case, parse_case};
use super::super::v3_case;
use super::{CliEdge, edge_env};

/// The variables a CLI child reads its proxy and trust root from, as the Python test names them.
const EDGE_VARIABLES: [&str; 8] = [
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "REQUESTS_CA_BUNDLE",
    "SSL_CERT_FILE",
    "http_proxy",
    "https_proxy",
    "no_proxy",
];
const PROXY_VARIABLES: [&str; 4] = ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"];
const CA_VARIABLES: [&str; 2] = ["SSL_CERT_FILE", "REQUESTS_CA_BUNDLE"];
/// No edge answers this host, so a request to it has no scripted reply.
const UNSCRIPTED_HOST: &str = "unscripted-provider.invalid";
/// The host the routed probe asks its edge for.
const PROVIDER_HOST: &str = "scripted-provider.invalid";
const LOOPBACK_PATH: &str = "/loopback-probe";
const VENV_PYTHON: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../.venv/bin/python");
/// A loopback daemon URL away from the operator's ports, for the probe that never dials it.
const TARGET_URL: &str = "http://127.0.0.1:39118";

/// The recorded `schema --help` cli case named `name`.
fn named_case(name: &str) -> Case {
    let (mut value, _) = v3_case("cli_schema_help.json");
    value["name"] = json!(name);
    parse_case(&value).expect("the renamed cli case loads")
}

/// A probe that names the edge variables it sees and whether both trust-root variables name
/// `ca`, then, only with a proxy, calls its daemon URL directly (when `loopback`) and asks the
/// proxy for `host`.
fn edge_probe(dir: &Path, ca: &Path, host: &str, loopback: bool) -> PathBuf {
    let names: Vec<String> = EDGE_VARIABLES
        .iter()
        .map(|name| format!("{name:?}"))
        .collect();
    let loopback = if loopback { "True" } else { "False" };
    let body = format!(
        "#!{VENV_PYTHON} -I\n\
         import os\nimport sys\nimport urllib.request\n\
         NAMES = ({names},)\n\
         print('names=' + ','.join(sorted(n for n in NAMES if n in os.environ)))\n\
         trust = {{os.environ.get(n) for n in ('SSL_CERT_FILE', 'REQUESTS_CA_BUNDLE')}}\n\
         print('ca=' + ('match' if trust == {{{ca:?}}} else 'differs'))\n\
         if not os.environ.get('HTTPS_PROXY'):\n    sys.exit(4)\n\
         if {loopback}:\n\
         \x20   with urllib.request.urlopen(os.environ['GOBBY_DAEMON_URL'] + '{LOOPBACK_PATH}', \
         timeout=10):\n\
         \x20       print('loopback=direct')\n\
         try:\n\
         \x20   urllib.request.urlopen('https://{host}/v1/probe', timeout=10)\n\
         except OSError:\n\
         \x20   print('provider=refused')\n",
        names = names.join(", "),
        ca = ca.to_string_lossy(),
    );
    let path = dir.join("gobby-edge-probe");
    std::fs::write(&path, body).expect("write probe");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod probe");
    path
}

/// A loopback listener that answers every connection with `reply` and logs its request line.
struct Listener {
    address: SocketAddr,
    lines: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    fn start(reply: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback listener");
        listener
            .set_nonblocking(true)
            .expect("a non-blocking listener");
        let address = listener.local_addr().expect("the listener address");
        let lines = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (logged, stopping) = (Arc::clone(&lines), Arc::clone(&stop));
        let thread = std::thread::spawn(move || {
            while !stopping.load(Ordering::SeqCst) {
                let Ok((stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut reader = BufReader::new(&stream);
                let mut head = String::new();
                if reader.read_line(&mut head).is_ok() {
                    logged
                        .lock()
                        .expect("the request log")
                        .push(head.trim_end().to_owned());
                    let mut line = String::new();
                    while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
                        line.clear();
                    }
                }
                let _ = (&stream).write_all(reply.as_bytes());
            }
        });
        Self {
            address,
            lines,
            stop,
            thread: Some(thread),
        }
    }

    /// Stop serving and return every request line, in arrival order.
    fn finish(mut self) -> Vec<String> {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            thread.join().expect("the listener thread");
        }
        self.lines.lock().expect("the request log").clone()
    }
}

const EDGE_REFUSAL: &str =
    "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const DAEMON_REPLY: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";

fn stdout_values(run: &Value, prefix: &str) -> Vec<String> {
    run["stdout"]
        .as_str()
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.strip_prefix(prefix))
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_edge_env_names_the_proxy_the_test_authority_and_keeps_loopback_direct() {
    let edge = CliEdge::new(
        "127.0.0.1:39119".parse().expect("a loopback address"),
        PathBuf::from("/nonexistent/gobby-edge/edge-ca.pem"),
        Arc::default(),
    );
    let env: BTreeMap<&str, String> = edge_env(&edge).into_iter().collect();
    let names: Vec<&str> = env.keys().copied().collect();
    assert_eq!(
        names,
        EDGE_VARIABLES.to_vec(),
        "the sealed child's edge variables differ from the Python sandbox's"
    );
    let off: Vec<&str> = PROXY_VARIABLES
        .into_iter()
        .filter(|name| env.get(name).map(String::as_str) != Some("http://127.0.0.1:39119"))
        .collect();
    assert!(
        off.is_empty(),
        "proxy variables not naming the edge: {off:?}"
    );
    for name in ["NO_PROXY", "no_proxy"] {
        let exempt: BTreeSet<&str> = env
            .get(name)
            .map_or("", String::as_str)
            .split(',')
            .collect();
        assert_eq!(
            exempt,
            BTreeSet::from(["127.0.0.1", "::1", "localhost"]),
            "{name} does not keep exactly the loopback hosts direct"
        );
    }
    // Compared without printing: the trust root is a path of the edge.
    let untrusted: Vec<&str> = CA_VARIABLES
        .into_iter()
        .filter(|name| env.get(name).map(Path::new) != Some(edge.ca_file.as_path()))
        .collect();
    assert!(
        untrusted.is_empty(),
        "trust-root variables not naming the edge's authority: {untrusted:?}"
    );
}

#[test]
fn a_sealed_child_reaches_a_provider_through_the_edge_and_its_daemon_directly() {
    let dir = tempfile::tempdir().expect("probe dir");
    let ca = dir.path().join("edge-ca.pem");
    let edge_listener = Listener::start(EDGE_REFUSAL);
    let daemon = Listener::start(DAEMON_REPLY);
    // This listener gives the scripted denial used by the probe.
    let edge = CliEdge::new(edge_listener.address, ca.clone(), Arc::default());
    let url = format!("http://{}", daemon.address);
    let probe = edge_probe(dir.path(), &ca, PROVIDER_HOST, true);
    let run = run_sealed_through(
        &named_case("cli_probe_routed"),
        &probe,
        &url,
        Some(PROBE_RUN_DATABASE_URL),
        &edge,
    );
    let (edge_lines, daemon_lines) = (edge_listener.finish(), daemon.finish());
    let run = run.expect("the routed probe runs");

    assert_eq!(
        stdout_values(&run.response, "names="),
        vec![EDGE_VARIABLES.join(",")],
        "the sealed child does not see the edge variables: {}",
        run.response
    );
    assert_eq!(
        stdout_values(&run.response, "ca="),
        vec!["match".to_owned()],
        "{}",
        run.response
    );
    assert_eq!(
        edge_lines,
        vec![format!("CONNECT {PROVIDER_HOST}:443 HTTP/1.1")],
        "the sealed child's provider call did not go through the edge"
    );
    assert_eq!(
        daemon_lines,
        vec![format!("GET {LOOPBACK_PATH} HTTP/1.1")],
        "the sealed child did not reach its loopback daemon directly"
    );
    assert_eq!(run.response["exit"], json!(0), "{}", run.response);
}

#[test]
fn a_sealed_child_that_reaches_a_provider_with_no_scripted_reply_fails_closed_naming_the_case() {
    let dir = tempfile::tempdir().expect("probe dir");
    let name = "cli_probe_unscripted";
    let probe = edge_probe(
        dir.path(),
        &dir.path().join("edge-ca.pem"),
        UNSCRIPTED_HOST,
        false,
    );
    let result = run_sealed_with_database(
        &named_case(name),
        &probe,
        TARGET_URL,
        Some(PROBE_RUN_DATABASE_URL),
    );
    let refused = match &result {
        Err(DriverError::Shape(detail)) => {
            detail.contains(name) && detail.contains(UNSCRIPTED_HOST)
        }
        _ => false,
    };
    assert!(
        refused,
        "a sealed child that reached {UNSCRIPTED_HOST} with no edge is not refused naming the \
         case and the host: {result:?}"
    );
}

#[test]
fn a_sealed_child_with_a_caller_edge_fails_closed_on_an_unscripted_host() {
    let dir = tempfile::tempdir().expect("probe dir");
    let edge = super::ClosedEdge::start(dir.path()).expect("caller edge");
    let name = "cli_probe_caller_edge";
    let probe = edge_probe(dir.path(), &edge.edge().ca_file, UNSCRIPTED_HOST, false);

    let result = run_sealed_through(
        &named_case(name),
        &probe,
        TARGET_URL,
        Some(PROBE_RUN_DATABASE_URL),
        edge.edge(),
    );

    assert!(
        matches!(&result, Err(DriverError::Shape(detail))
            if detail.contains(name) && detail.contains(UNSCRIPTED_HOST)),
        "the caller edge reached {UNSCRIPTED_HOST} without a typed case refusal: {result:?}"
    );

    std::fs::write(&probe, "#!/bin/sh\nexit 0\n").expect("write probe without provider calls");
    let next = run_sealed_through(
        &named_case("cli_probe_reuse_caller_edge"),
        &probe,
        TARGET_URL,
        Some(PROBE_RUN_DATABASE_URL),
        edge.edge(),
    )
    .expect("an earlier hit does not fail a later case");
    assert_eq!(next.response["exit"], json!(0));
}

/// How long the quiet probe and the daemon stand-in wait on each other's handshake file.
const HANDSHAKE: Duration = Duration::from_secs(30);

/// A child that makes no provider call: it marks `started`, waits (for at most `HANDSHAKE`)
/// for `done`, and says whether it saw it.
fn quiet_probe(dir: &Path, started: &Path, done: &Path) -> PathBuf {
    let rounds = HANDSHAKE.as_millis() / 50;
    let body = format!(
        "#!/bin/sh\n\
         : > '{started}'\n\
         i=0\n\
         while [ ! -f '{done}' ] && [ \"$i\" -lt {rounds} ]; do /bin/sleep 0.05; i=$((i + 1)); \
         done\n\
         if [ -f '{done}' ]; then echo daemon_hit=seen; else echo daemon_hit=missing; fi\n",
        started = started.display(),
        done = done.display(),
    );
    let path = dir.join("gobby-quiet-probe");
    std::fs::write(&path, body).expect("write quiet probe");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod quiet probe");
    path
}

/// Stand in for the family daemon: once the child has started, ask the shared edge for a host no
/// edge script answers, then let the child exit.
fn daemon_provider_request(proxy: SocketAddr, started: &Path, done: &Path) {
    let deadline = std::time::Instant::now() + HANDSHAKE;
    while !started.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    if let Ok(mut stream) = std::net::TcpStream::connect(proxy) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let request = format!(
            "CONNECT {UNSCRIPTED_HOST}:443 HTTP/1.1\r\nHost: {UNSCRIPTED_HOST}:443\r\n\r\n"
        );
        if stream.write_all(request.as_bytes()).is_ok() {
            let mut reply = String::new();
            let _ = BufReader::new(&stream).read_line(&mut reply);
        }
    }
    std::fs::write(done, "done").expect("write the daemon handshake");
}

#[test]
fn a_daemon_request_through_a_shared_caller_edge_during_a_sealed_run_is_not_blamed_on_the_child() {
    let dir = tempfile::tempdir().expect("probe dir");
    let edge = super::ClosedEdge::start(dir.path()).expect("caller edge");
    let (started, done) = (
        dir.path().join("child-started"),
        dir.path().join("daemon-done"),
    );
    let probe = quiet_probe(dir.path(), &started, &done);
    let proxy = edge.edge().proxy;
    let daemon = {
        let (started, done) = (started.clone(), done.clone());
        std::thread::spawn(move || daemon_provider_request(proxy, &started, &done))
    };

    let result = run_sealed_through(
        &named_case("cli_probe_quiet_child"),
        &probe,
        TARGET_URL,
        Some(PROBE_RUN_DATABASE_URL),
        edge.edge(),
    );
    daemon.join().expect("the daemon stand-in");
    let logged = edge
        .edge()
        .unscripted_since(0)
        .expect("the shared edge's host log");

    assert!(
        logged.iter().any(|host| host == UNSCRIPTED_HOST),
        "the daemon stand-in's request never reached the shared edge: {logged:?}"
    );
    assert!(
        result.is_ok(),
        "the daemon's own provider request during the run was blamed on the CLI child: {:?}",
        result.as_ref().err()
    );
    let run = result.expect("the quiet probe's run");
    assert_eq!(
        stdout_values(&run.response, "daemon_hit="),
        vec!["seen".to_owned()],
        "{}",
        run.response
    );
    assert_eq!(run.response["exit"], json!(0), "{}", run.response);
}
