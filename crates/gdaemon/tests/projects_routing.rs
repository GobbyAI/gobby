//! Projects stdio compatibility alongside the native REST initialization tests.

use std::io::{BufRead, BufReader, ErrorKind};
use std::net::TcpListener;

use serde_json::Value;

use crate::common::gw2_harness::{STDIO_REPLY, gmcp_binary, stdio_exchange, stdio_server};

#[test]
fn stdio_init_matches_python_without_an_init_request() {
    let case: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/projects_stdio_init_project_named.json"
    ))
    .unwrap();
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let daemon_url = format!("http://{}", listener.local_addr().unwrap());
    let home = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let mut arguments = case["invocation"]["arguments"].clone();
    arguments["project_path"] = Value::String(checkout.path().to_str().unwrap().to_owned());

    let reply = stdio_exchange(
        stdio_server(&gmcp_binary(), home.path(), checkout.path(), &daemon_url),
        "init_project",
        &arguments,
        STDIO_REPLY,
    )
    .unwrap();

    assert_eq!(reply, case["response"]);
    // The stdio process has exited. Any queued request must be its startup health probe.
    loop {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == ErrorKind::WouldBlock => break,
            Err(error) => panic!("accept gmcp HTTP connection: {error}"),
        };
        let mut request_line = String::new();
        BufReader::new(stream)
            .read_line(&mut request_line)
            .expect("read gmcp HTTP request line");
        // The child can exit before its startup connection sends a request line.
        if !request_line.ends_with("\r\n") {
            continue;
        }
        let mut fields = request_line.split_ascii_whitespace();
        assert_eq!(
            (fields.next(), fields.next()),
            (Some("GET"), Some("/api/health")),
            "unexpected gmcp HTTP request: {request_line:?}"
        );
    }
    assert!(!checkout.path().join(".gobby/project.json").exists());
}
