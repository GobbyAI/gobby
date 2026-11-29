//! A streaming response in flight when the stop drains the worker: the download is cut, and after
//! the relaunch serves, no worker has received the request a second time.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use serde_json::{Value, json};

use super::{Drain, Leg, assert_clean, case, start, test_hub, wait_until};

/// The archive's size: random content, so it streams as large as it is.
const MEBIBYTES: usize = 64;
/// What the test reads of the download before the stop, so the response is in flight.
const FIRST_READ: usize = 64 * 1024;
/// How long the relaunched daemon is watched for a second arrival of the request.
const REPLAY_WATCH: Duration = Duration::from_secs(15);
const REQUEST_LOG: &str = "recovery-requests.jsonl";
const SUFFIX: &str = "/transcript";

/// One session whose archived transcript is the download.
fn reader() -> Value {
    json!([{
        "label": "reader",
        "status": "idle",
        "session_type": "terminal",
        "source": "claude",
        "age_minutes": 0,
        "run": null,
    }])
}

/// Opens `GET path` on the front door and reads the head and `FIRST_READ` body bytes. The read
/// waits as long as it takes; only the server side ends the stream.
fn open_download(drain: &Drain, path: &str) -> Result<(TcpStream, Vec<u8>), String> {
    let front_door = drain.daemon.front_door();
    let address = front_door.trim_start_matches("http://");
    let mut stream =
        TcpStream::connect(address).map_err(|error| format!("connect {address}: {error}"))?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
        drain.daemon.operator_key()
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("send the download request: {error}"))?;
    let mut received = Vec::new();
    let mut buffer = [0_u8; 8192];
    while body_start(&received).is_none_or(|start| received.len() - start < FIRST_READ) {
        let read = stream
            .read(&mut buffer)
            .map_err(|error| format!("read the download: {error}"))?;
        if read == 0 {
            return Err(format!(
                "the download ended before {FIRST_READ} body bytes: {}",
                String::from_utf8_lossy(&received[..received.len().min(512)])
            ));
        }
        received.extend_from_slice(&buffer[..read]);
    }
    Ok((stream, received))
}

fn body_start(received: &[u8]) -> Option<usize> {
    received
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|at| at + 4)
}

/// Reads what is left of the stream until the server ends it, and returns the byte count.
fn drain_stream(stream: &mut TcpStream) -> usize {
    let mut total = 0;
    let mut buffer = [0_u8; 65536];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return total,
            Ok(read) => total += read,
        }
    }
}

/// The worker pids the request log records for `path`, one per arrival.
fn arrivals(drain: &Drain, path: &str) -> Vec<Value> {
    super::json_lines(&drain.home, REQUEST_LOG)
        .into_iter()
        .filter(|record| record["path"] == json!(path))
        .map(|record| record["pid"].clone())
        .collect()
}

#[test]
fn a_streaming_response_cut_by_the_stop_is_not_sent_again_after_the_relaunch() {
    let Some(_url) = test_hub() else { return };
    let mut streaming = case(
        "drain-streaming",
        reader(),
        &[],
        json!({"requests": SUFFIX}),
    );
    streaming["seed"]["transcripts"] = json!([{"session": "reader", "mebibytes": MEBIBYTES}]);
    let mut drain = start(&streaming, Leg::Rust).expect("start");
    let mut failures = Vec::new();
    if let Err(failure) = drain.wait_served(Leg::Rust) {
        failures.push(failure);
        failures.extend(drain.teardown());
        return assert_clean(&failures);
    }
    let session = drain.session_ids["reader"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let path = format!("/api/sessions/{session}{SUFFIX}");
    let worker = drain.daemon.current_worker_pid();
    let (mut stream, head) = match open_download(&drain, &path) {
        Ok(opened) => opened,
        Err(failure) => {
            failures.push(failure);
            failures.extend(drain.teardown());
            return assert_clean(&failures);
        }
    };
    if !head.starts_with(b"HTTP/1.1 200") {
        failures.push(format!(
            "the download is served: {}",
            String::from_utf8_lossy(&head[..head.len().min(512)])
        ));
    }
    // The test holds the rest of the body back until gdaemon has exited, so the stop meets the
    // response in flight.
    if let Err(failure) = drain.stop_daemon() {
        failures.push(failure);
    }
    let body = head.len() - body_start(&head).unwrap_or(head.len()) + drain_stream(&mut stream);
    let full = MEBIBYTES << 20;
    if body >= full {
        failures.push(format!(
            "the stop cut the download: {body} of {full} body bytes arrived"
        ));
    }
    if let Err(error) = drain.daemon.relaunch() {
        failures.push(format!("relaunch: {error}"));
    } else if let Err(failure) = drain.wait_served(Leg::Rust) {
        failures.push(failure);
    }
    // A replay would arrive after the relaunch serves; watch for it, then count.
    let replayed = wait_until(REPLAY_WATCH, || arrivals(&drain, &path).len() > 1);
    let seen = arrivals(&drain, &path);
    if replayed || seen.len() != 1 || seen.first() != worker.map(|pid| json!(pid)).as_ref() {
        failures.push(format!(
            "the first worker ({worker:?}) received the request once and no worker again: {seen:?}"
        ));
    }
    failures.extend(drain.teardown());
    assert_clean(&failures);
}
