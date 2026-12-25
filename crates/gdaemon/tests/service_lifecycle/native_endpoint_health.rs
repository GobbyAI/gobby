//! Native AI owns generation endpoint health in a full daemon: the worker never starts its own
//! loop, `/api/admin/status` serves the native cache, a configuration change refreshes it, and
//! an orderly stop ends the owner with a probe in flight.

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use gobby_test_support::full_daemon::{FullDaemon, SeedContext};
use gobby_test_support::http_sender::agent;
use serde_json::{Value, json};

use super::{
    BOOTED, BOOTSTRAP, Case, GDAEMON, REPO_ROOT, get, home_of, op_records, rust_serve, seed,
    test_hub, wait_open, wait_until,
};

const FIRST: &str = "synthetic-first";
const SECOND: &str = "synthetic-second";
const MODEL: &str = "synthetic-model";
const REBOUND: &str = "synthetic-rebound";
const STATUS: &str = "/api/admin/status";
const VALUES: &str = "/api/config/values";
/// Shorter than the owner's 60 s refresh interval, so only a configuration change explains a
/// refresh seen within it.
const REFRESH: Duration = Duration::from_secs(30);
const STOP: Duration = Duration::from_secs(60);

/// Routes the AI and status families Native and configures one endpoint before launch.
const NATIVE_AI: &str = r#"
import json
import os
import sys
from pathlib import Path

from gobby.config.bootstrap_io import update_bootstrap_yaml
from gobby.storage.config_mutations import ConfigMutations, ConfigPatch
from gobby.storage.hub.postgres import PostgresHubDatabase


def route(data):
    routes = data.setdefault("front_door", {}).setdefault("routes", {})
    routes["ai"] = "native"
    routes["obs"] = "native"


update_bootstrap_yaml(Path(sys.argv[1]) / "bootstrap.yaml", route)
mutations = ConfigMutations(PostgresHubDatabase(os.environ["SEED_DATABASE_URL"]))
mutations.patch_internal(
    expected_revision=mutations.repository.current_revision(),
    patch=ConfigPatch(values=json.loads(sys.argv[2])),
    source="e2e-fixture",
)
"#;

/// A loopback model catalog that counts its reads and can hold them unanswered.
struct Endpoint {
    base: String,
    reads: Arc<AtomicUsize>,
    hold: Arc<AtomicBool>,
    /// Held reads whose client has gone.
    dropped: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    listener: Option<JoinHandle<()>>,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(listener) = self.listener.take() {
            listener.thread().unpark();
            listener.join().expect("join the synthetic endpoint");
        }
    }
}

impl Endpoint {
    fn serve() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the synthetic endpoint");
        listener
            .set_nonblocking(true)
            .expect("bound listener shutdown");
        let address = listener.local_addr().expect("the endpoint address");
        let mut endpoint = Self {
            base: format!("http://{address}/v1"),
            reads: Arc::default(),
            hold: Arc::default(),
            dropped: Arc::default(),
            stop: Arc::default(),
            listener: None,
        };
        let (reads, hold, dropped) = (
            Arc::clone(&endpoint.reads),
            Arc::clone(&endpoint.hold),
            Arc::clone(&endpoint.dropped),
        );
        let stop = Arc::clone(&endpoint.stop);
        endpoint.listener = Some(thread::spawn(move || {
            let mut replies = Vec::new();
            while !stop.load(Ordering::SeqCst) {
                let stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        thread::park_timeout(Duration::from_millis(10));
                        continue;
                    }
                    Err(error) => panic!("accept a synthetic probe: {error}"),
                };
                let (reads, hold, dropped) =
                    (Arc::clone(&reads), Arc::clone(&hold), Arc::clone(&dropped));
                replies.push(thread::spawn(move || {
                    answer(stream, &reads, &hold, &dropped)
                }));
            }
            for reply in replies {
                reply.join().expect("join the synthetic probe reply");
            }
        }));
        endpoint
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

fn answer(mut stream: TcpStream, reads: &AtomicUsize, hold: &AtomicBool, dropped: &AtomicUsize) {
    // Some platforms inherit the listener's nonblocking mode on accept.
    stream
        .set_nonblocking(false)
        .expect("wait for probe bytes or client disconnect");
    stream
        .set_read_timeout(Some(STOP))
        .expect("bound probe reads");
    stream
        .set_write_timeout(Some(STOP))
        .expect("bound probe replies");
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return,
        }
    }
    if !head.starts_with(b"GET /v1/models ") {
        return;
    }
    let held = hold.load(Ordering::SeqCst);
    reads.fetch_add(1, Ordering::SeqCst);
    if held {
        // Only a disconnect proves the probe ended. A timeout is not a disconnect.
        match stream.read(&mut byte) {
            Ok(0) => {
                dropped.fetch_add(1, Ordering::SeqCst);
            }
            Err(error) if error.kind() == ErrorKind::ConnectionReset => {
                dropped.fetch_add(1, Ordering::SeqCst);
            }
            Err(error) => panic!("held probe read failed: {:?}", error.kind()),
            Ok(_) => panic!("unexpected bytes following the held probe request"),
        }
        return;
    }
    let body = json!({"data": [{"id": MODEL}, {"id": REBOUND}]}).to_string();
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    // A client that has gone leaves nothing to answer.
    let _ = stream.write_all(format!("{head}{body}").as_bytes());
}

fn endpoint_values(name: &str, base: &str, model: &str) -> Value {
    let prefix = format!("ai.generation.endpoints.{name}");
    json!({
        (format!("{prefix}.protocol")): "openai-compatible",
        (format!("{prefix}.api_base")): base,
        (format!("{prefix}.model")): model,
    })
}

fn route_native_ai(context: &SeedContext<'_>, values: &Value) -> Result<(), String> {
    let output = Command::new(context.python)
        .arg("-c")
        .arg(NATIVE_AI)
        .arg(context.home)
        .arg(values.to_string())
        .current_dir(context.repo_root)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("SEED_DATABASE_URL", context.database_url)
        .env("HOME", context.home)
        .env("GOBBY_HOME", context.home)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("PYTHONPATH", context.repo_root.join("src"))
        .output()
        .map_err(|error| format!("run the native AI seed: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("the native AI seed exited with {}", output.status))
    }
}

fn start_native(values: Value) -> FullDaemon {
    FullDaemon::builder(Path::new(GDAEMON), Path::new(REPO_ROOT))
        .backend_script(BOOTSTRAP)
        .ready_on_file(BOOTED)
        .serve_binary(&rust_serve())
        .seed(move |context| {
            let key = seed(Case::default())(context)?;
            route_native_ai(context, &values)?;
            Ok(key)
        })
        .start()
        .expect("the Rust-mode daemon starts with AI Native")
}

/// The status reply's endpoint rows as (name, model, healthy, served model).
fn rows(daemon: &FullDaemon) -> Vec<Value> {
    let Some((200, body)) = get(daemon, STATUS) else {
        return Vec::new();
    };
    body["generation_endpoints"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    json!([
                        row["name"],
                        row["model"],
                        row["healthy"],
                        row["served_model"]
                    ])
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Waits for the status rows to equal `expected` and returns the rows last seen.
fn rows_become(daemon: &FullDaemon, expected: &[Value]) -> Vec<Value> {
    let mut last = Vec::new();
    wait_until(REFRESH, || {
        last = rows(daemon);
        last == expected
    });
    last
}

fn patch(daemon: &FullDaemon, values: &Value) {
    let (status, current) = get(daemon, VALUES).expect("read the configuration");
    assert_eq!(status, 200, "the configuration is readable");
    let body = json!({"expected_revision": current["revision"], "values": values});
    let answer = agent()
        .request("PATCH", &format!("{}{VALUES}", daemon.front_door()))
        .set(
            "Authorization",
            &format!("Bearer {}", daemon.operator_key()),
        )
        .set("Content-Type", "application/json")
        .send_string(&body.to_string());
    let status = match answer {
        Ok(response) => response.status(),
        Err(error) => error
            .into_response()
            .map_or(0, |response| response.status()),
    };
    assert_eq!(status, 200, "the configuration change is accepted");
}

#[test]
fn native_ai_owns_endpoint_health_from_start_through_stop() {
    let Some(_url) = test_hub() else { return };
    let (first, second) = (Endpoint::serve(), Endpoint::serve());
    let mut daemon = start_native(endpoint_values(FIRST, &first.base, MODEL));
    let home = home_of(&daemon);
    assert!(wait_open(&daemon), "the generation opened");

    // One owner: the worker's start list completed without the health entry.
    assert_eq!(
        op_records(&home, "start_startup_ready").len(),
        1,
        "the worker's start list completed"
    );
    assert_eq!(
        op_records(&home, "start_generation_endpoint_health"),
        Vec::<Value>::new(),
        "the worker starts no endpoint health loop while AI is Native"
    );

    let healthy = |name: &str| json!([name, MODEL, true, MODEL]);
    let expected = [healthy(FIRST)];
    assert_eq!(
        rows_become(&daemon, &expected),
        expected,
        "admin status serves the native owner's cached row"
    );
    assert_eq!(first.reads(), 1, "one owner probed the endpoint once");
    for _ in 0..3 {
        assert_eq!(rows(&daemon), expected);
    }
    assert_eq!(first.reads(), 1, "a status read probes nothing");

    patch(&daemon, &endpoint_values(SECOND, &second.base, MODEL));
    let expected = [healthy(FIRST), healthy(SECOND)];
    assert_eq!(
        rows_become(&daemon, &expected),
        expected,
        "a configuration epoch refreshes the cached rows before the interval"
    );
    assert_eq!(
        second.reads(),
        1,
        "one owner probed the added endpoint once"
    );

    // Stop with a probe in flight: the owner ends with the daemon and probes no more.
    second.hold.store(true, Ordering::SeqCst);
    patch(&daemon, &endpoint_values(SECOND, &second.base, REBOUND));
    assert!(
        wait_until(REFRESH, || second.reads() == 2),
        "the rebound endpoint is probed"
    );
    assert_eq!(
        second.dropped.load(Ordering::SeqCst),
        0,
        "the held probe is still connected at the stop request"
    );
    daemon.request_stop().expect("ask the daemon to stop");
    let status = daemon
        .wait_exit(STOP)
        .expect("wait for the daemon")
        .expect("the daemon exits within the stop ceiling");
    assert!(status.success(), "an orderly stop: {status}");
    assert!(
        wait_until(Duration::from_secs(5), || {
            second.dropped.load(Ordering::SeqCst) == 1
        }),
        "the held probe ended with its owner"
    );
    let after = (first.reads(), second.reads());
    assert!(
        !wait_until(Duration::from_secs(2), || {
            (first.reads(), second.reads()) != after
        }),
        "nothing probes after the daemon exits"
    );
}
