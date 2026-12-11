use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use gobby_daemon::front_door::FrontDoor;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use crate::common;

/// Bound on every awaited step, so a stall fails inside the test body.
const STEP: Duration = Duration::from_secs(5);

pub(crate) async fn within<T>(context: &str, future: impl Future<Output = T>) -> T {
    match timeout(STEP, future).await {
        Ok(value) => value,
        Err(_) => panic!("{context}: no progress within {STEP:?}"),
    }
}

pub(crate) const KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";

pub(crate) fn upgrade_request(path: &str, extra: &[(&str, &str)]) -> String {
    let mut request = format!(
        "GET {path} HTTP/1.1\r\nhost: gobby.test\r\nupgrade: websocket\r\nconnection: Upgrade\r\n\
         sec-websocket-key: {KEY}\r\nsec-websocket-version: 13\r\n"
    );
    for (name, value) in extra {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    request
}

pub(crate) async fn handshake(addr: SocketAddr, request: String) -> (TcpStream, String, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.expect("connect public");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write handshake");
    let (head, rest) = common::read_head(&mut stream).await;
    (stream, head, rest)
}

pub(crate) fn status(head: &str) -> u16 {
    head.split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status in {head}"))
}

pub(crate) fn header_value(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().to_owned())
    })
}

pub(crate) async fn body_after(stream: &mut TcpStream, head: &str, mut rest: Vec<u8>) -> Vec<u8> {
    let length: usize = header_value(head, "content-length")
        .expect("refusal carries a content-length")
        .parse()
        .expect("numeric content-length");
    within(
        "refusal body",
        common::read_exact_into(stream, &mut rest, length),
    )
    .await;
    rest.truncate(length);
    rest
}

pub(crate) async fn serve_front_door_on(door: FrontDoor, bind: SocketAddr) -> SocketAddr {
    let door = Arc::new(door);
    let listener = TcpListener::bind(bind).await.expect("front door listener");
    let address = listener.local_addr().expect("front door address");
    tokio::spawn(async move {
        while let Ok((stream, peer)) = listener.accept().await {
            let door = door.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<hyper::body::Incoming>| {
                    let door = door.clone();
                    async move {
                        let request = request.map(Body::new);
                        Ok::<_, std::convert::Infallible>(door.handle(request, peer, false).await)
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .with_upgrades()
                    .await;
            });
        }
    });
    address
}
