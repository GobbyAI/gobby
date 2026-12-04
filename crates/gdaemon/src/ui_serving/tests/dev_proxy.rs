//! The dev UI proxy, called as its route will call it, in front of a raw stub of the dev server.
//!
//! The expected values are what `vite_proxy` (`src/gobby/servers/_app_ui.py:241-276`) answers
//! with httpx 0.28.1 and Starlette, except where a test says that the native proxy differs.
//! The stub is a plain socket, so no library hides a header or a target.

use std::convert::Infallible;
use std::io;
use std::net::{IpAddr, Ipv6Addr};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderValue, Request};
use bytes::Bytes;
use futures_util::stream;
use http_body_util::BodyExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

use super::hmr::{Answer, Dial, Head, Vite, assert_waited, skip, v4, within};
use crate::ui_serving::dev_proxy;

/// Python's 502 (`_app_ui.py:264-266`).
const UNAVAILABLE: (u16, Option<&str>, &str) = (
    502,
    Some("application/json"),
    r#"{"detail":"Vite dev server unavailable"}"#,
);

/// The proxy's answer. Each byte of a header value is one character.
#[derive(Debug)]
struct Answered {
    status: u16,
    headers: Vec<(String, String)>,
    body: Bytes,
}

impl Answered {
    fn get(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// The status, the body's type and the body.
    fn text(&self) -> (u16, Option<&str>, &str) {
        let body = std::str::from_utf8(&self.body).expect("a UTF-8 body");
        (self.status, self.get("content-type"), body)
    }
}

/// A request as Vite got it, its body without the framing.
#[derive(Debug)]
struct Asked {
    head: Head,
    body: Vec<u8>,
}

/// Runs the proxy in a task of its own, so its future must be `Send`, as a route family's is.
fn ask(request: Request<Body>, ui_port: u16) -> JoinHandle<Answered> {
    tokio::spawn(async move {
        let (parts, body) = dev_proxy::proxy(request, ui_port).await.into_parts();
        let headers = parts
            .headers
            .iter()
            .map(|(name, value)| {
                let value = value.as_bytes().iter().copied().map(char::from).collect();
                (name.to_string(), value)
            })
            .collect();
        let body = body.collect().await.expect("a whole answer").to_bytes();
        Answered {
            status: parts.status.as_u16(),
            headers,
            body,
        }
    })
}

async fn answer(asked: JoinHandle<Answered>) -> Answered {
    within("the proxy's answer", asked)
        .await
        .expect("the proxy does not panic")
}

/// A request as the daemon's listener hands it on: origin form, and the client's `Host`.
fn request(method: &str, target: &str, headers: &[(&str, &str)], body: Body) -> Request<Body> {
    let mut request = Request::builder()
        .method(method)
        .uri(target)
        .header("host", "daemon.test");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.body(body).expect("a request")
}

fn get(target: &str) -> Request<Body> {
    request("GET", target, &[], Body::empty())
}

/// An answer of Vite's: `head` is the status and the headers, without the last line break.
fn reply(head: &str, body: &[u8]) -> Vec<u8> {
    let head = format!("HTTP/1.1 {head}\r\nConnection: close\r\n\r\n");
    [head.as_bytes(), body].concat()
}

fn ok() -> Vec<u8> {
    reply("200 OK\r\nContent-Length: 2", b"ok")
}

/// Appends the next `size` bytes to `body`, or what came before the connection ended.
async fn read_part(stream: &mut TcpStream, size: usize, body: &mut Vec<u8>) -> io::Result<()> {
    let read = stream.take(size as u64).read_to_end(body).await?;
    if read == size {
        Ok(())
    } else {
        Err(io::ErrorKind::UnexpectedEof.into())
    }
}

/// Reads a request's body up to the end its own framing names.
async fn read_body(dial: &mut Dial) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    if let Some(length) = dial.request.get("content-length") {
        let length = length.parse().expect("a length");
        read_part(&mut dial.stream, length, &mut body).await?;
    } else if dial.request.get("transfer-encoding").is_some() {
        loop {
            let mut line = String::new();
            while !line.ends_with("\r\n") {
                line.push(char::from(dial.stream.read_u8().await?));
            }
            let size = usize::from_str_radix(line.trim_end(), 16).expect("a chunk's size");
            read_part(&mut dial.stream, size, &mut body).await?;
            let end = dial.stream.read_u16().await?;
            assert_eq!(end.to_be_bytes(), *b"\r\n", "the end of a chunk");
            if size == 0 {
                break;
            }
        }
    }
    Ok(body)
}

/// One request and Vite's `reply` to it: what the client got, and what Vite got, or `None`
/// when the proxy answered without it.
async fn exchange(request: Request<Body>, reply: &[u8]) -> (Answered, Option<Asked>) {
    let mut vite = Vite::start(v4(), Answer::Silent).await;
    let port = vite.port;
    let reply = reply.to_vec();
    let serving = tokio::spawn(async move {
        let mut dial = vite.dialled().await;
        let body = read_body(&mut dial).await.expect("a whole request");
        dial.stream
            .write_all(&reply)
            .await
            .expect("answer the proxy");
        Asked {
            head: dial.request,
            body,
        }
    });
    let answered = answer(ask(request, port)).await;
    if !serving.is_finished() {
        serving.abort();
        return (answered, None);
    }
    (answered, Some(serving.await.expect("the stub's part")))
}

/// The connection of a request that is still open, so the proxy may not have answered it.
async fn reached(vite: &mut Vite, asked: &mut JoinHandle<Answered>) -> Dial {
    tokio::select! {
        dial = vite.dialled() => dial,
        answered = asked => panic!("the proxy did not ask Vite: {answered:?}"),
    }
}

/// What Vite got beside the `Connection` header, sorted. That one is each client library's
/// own, and may say nothing of the client's.
fn upstream_headers(asked: Option<Asked>) -> Vec<(String, String)> {
    let mut headers = asked.expect("Vite was asked").head.headers;
    headers.retain(|(name, value)| {
        let own = name == "connection";
        assert!(
            !own || ["keep-alive", "close"].contains(&value.as_str()),
            "the client's Connection reached Vite: {value}"
        );
        !own
    });
    headers.sort();
    headers
}

fn owned(headers: &[(&str, &str)]) -> Vec<(String, String)> {
    let owned = |(name, value): &(&str, &str)| ((*name).to_owned(), (*value).to_owned());
    headers.iter().map(owned).collect()
}

type Part = io::Result<Bytes>;

/// A request body the test sends part by part. It ends when the sender is dropped.
fn upload() -> (mpsc::UnboundedSender<Part>, Body) {
    let (sender, mut parts) = mpsc::unbounded_channel();
    let parts = stream::poll_fn(move |context| parts.poll_recv(context));
    (sender, Body::from_stream(parts))
}

fn send(client: &mpsc::UnboundedSender<Part>, part: impl Into<Bytes>) {
    client
        .send(Ok(part.into()))
        .expect("the proxy still reads the upload");
}

/// The proxy is mounted for these six methods (`_app_ui.py:274-285`).
#[tokio::test]
async fn six_methods_forwarded() {
    let cases = [
        ("GET", "", "ok"),
        ("HEAD", "", ""),
        ("POST", "sent", "ok"),
        ("PUT", "sent", "ok"),
        ("PATCH", "sent", "ok"),
        ("DELETE", "sent", "ok"),
    ];
    let mut seen = Vec::new();
    for (method, sent, received) in cases {
        let length = sent.len().to_string();
        let headers = [("content-length", length.as_str())];
        let headers = if sent.is_empty() { &[][..] } else { &headers };
        let request = request(method, "/src/main.tsx", headers, Body::from(sent));
        let reply = reply("200 OK\r\nContent-Length: 2", received.as_bytes());
        let (answered, asked) = exchange(request, &reply).await;
        seen.push((
            answered.status,
            asked.map(|asked| (asked.head.line, asked.body)),
            answered.body,
        ));
    }
    let expected = cases.map(|(method, sent, received)| {
        let line = format!("{method} /src/main.tsx HTTP/1.1");
        (
            200,
            Some((line, sent.as_bytes().to_vec())),
            Bytes::from(received),
        )
    });
    assert_eq!(seen, expected);
}

/// The body is an async generator over the request's stream (`_app_ui.py:250-252`), with no
/// limit on its size. Vite has the first part while the client still holds back the others.
#[tokio::test]
async fn body_streamed_uncapped() {
    const PART: usize = 1 << 20;
    let length = (3 * PART).to_string();
    let mut vite = Vite::start(v4(), Answer::Silent).await;
    let (client, body) = upload();
    let headers = [("content-length", length.as_str())];
    let mut asked = ask(request("POST", "/upload", &headers, body), vite.port);

    send(&client, vec![b'a'; PART]);
    let mut dial = reached(&mut vite, &mut asked).await;
    let mut seen = Vec::new();
    within(
        "the first part",
        read_part(&mut dial.stream, PART, &mut seen),
    )
    .await
    .expect("the first part, before the others are sent");

    send(&client, vec![b'b'; PART]);
    send(&client, vec![b'c'; PART]);
    drop(client);
    within(
        "the other parts",
        read_part(&mut dial.stream, 2 * PART, &mut seen),
    )
    .await
    .expect("the other parts");
    let sent = [vec![b'a'; PART], vec![b'b'; PART], vec![b'c'; PART]].concat();
    assert!(seen == sent, "{} other bytes reached Vite", seen.len());

    dial.stream.write_all(&ok()).await.expect("answer");
    assert_eq!(answer(asked).await.status, 200);
}

/// A `Content-Length` is kept, and a body without one is sent in chunks, as httpx does.
/// httpx sends chunks for a request without a body too. The native proxy gives that one no
/// framing.
#[tokio::test]
async fn request_framing() {
    let streamed = || {
        let (client, body) = upload();
        send(&client, "four");
        body
    };
    let framing = |headers: &[(String, String)]| -> Vec<_> {
        let named = ["content-length", "transfer-encoding"];
        let framing = headers
            .iter()
            .filter(|(name, _)| named.contains(&name.as_str()));
        framing.cloned().collect()
    };
    type Case = (
        &'static str,
        &'static [(&'static str, &'static str)],
        bool,
        &'static [(&'static str, &'static str)],
    );
    let length = &[("content-length", "4")];
    let chunked = &[("transfer-encoding", "chunked")];
    // The chunks stand, and Vite must not read the body by the length.
    let both = &[("content-length", "9"), ("transfer-encoding", "chunked")];
    let cases: [Case; 6] = [
        ("POST", length, true, length),
        ("POST", chunked, true, chunked),
        ("POST", both, true, chunked),
        ("GET", chunked, true, chunked),
        ("GET", &[], false, &[]),
        ("HEAD", &[], false, &[]),
    ];
    for (method, headers, has_body, expected) in cases {
        let body = if has_body { streamed() } else { Body::empty() };
        let sent = if has_body { "four" } else { "" };
        let reply = reply("204 No Content", b"");
        let (answered, asked) = exchange(request(method, "/x", headers, body), &reply).await;
        assert_eq!(answered.status, 204, "{method} {headers:?}");
        let asked = asked.expect("Vite was asked");
        assert_eq!(
            (framing(&asked.head.headers), asked.body),
            (owned(expected), sent.as_bytes().to_vec()),
            "{method} {headers:?}"
        );
    }
}

/// The decoded path and the raw query are one string (`_app_ui.py:246-248`), which httpx
/// reads as an address: it splits it at the first `?` and `#`, removes dot segments and
/// escapes what is in neither of its safe sets (`httpx/_urlparse.py:49-61`, `:329-332`,
/// `:447-520`).
#[tokio::test]
async fn target_read_as_httpx_reads_it() {
    let cases = [
        ("/", "/"),
        ("/@id/__x00__plugin:a", "/@id/__x00__plugin:a"),
        // Escaped again, or not.
        ("/a%20b", "/a%20b"),
        ("/%C3%A9%E2%98%83", "/%C3%A9%E2%98%83"),
        ("/%22%3C%3E%60", "/%22%3C%3E%60"),
        ("/%7B%7D%7C%5E%5C%5B%5D", "/%7B%7D|^\\[]"),
        ("/%FF", "/%EF%BF%BD"),
        ("/%C2%80", "/%C2%80"),
        ("/a%25b", "/a%b"),
        ("/a%2541", "/a%41"),
        ("/a%2Fb", "/a/b"),
        // A decoded `?` starts the query, and a decoded `#` drops the rest.
        ("/a%3Fb=1", "/a?b=1"),
        ("/a%3Fb=1?c=2", "/a?b=1?c=2"),
        ("/a%3F", "/a?"),
        ("/a%3F%22%3C%3E%60%20", "/a?%22%3C%3E`%20"),
        ("/a%23b?c=2", "/a"),
        ("/a%3Fb%23c", "/a?b"),
        // Dot segments, in the path alone.
        ("/../a", "/a"),
        ("/%2E%2E/a", "/a"),
        ("/%252E%252E/a", "/%2E%2E/a"),
        ("/a/./b/../c", "/a/c"),
        ("/a/.", "/a"),
        ("/a/./", "/a/"),
        ("/a/..", "/"),
        ("/a//..", "/a"),
        ("/a/../..//b", "//b"),
        ("/a%3F/../b", "/a?/../b"),
        ("//x", "//x"),
        // The query.
        ("/a?", "/a"),
        ("/a?a=1&a=2&&b=", "/a?a=1&a=2&&b="),
        ("/a?x=%zz&y=%4", "/a?x=%zz&y=%4"),
        ("/a?u=%C3%A9&bad=%FF", "/a?u=%C3%A9&bad=%FF"),
        ("/a?q=%20+`{}|^\\[]'", "/a?q=%20+`{}|^\\[]'"),
        ("/a?import&t=/../y", "/a?import&t=/../y"),
    ];
    let mut seen = Vec::new();
    for (target, _) in cases {
        let (answered, asked) = exchange(get(target), &ok()).await;
        let upstream = asked.map(|asked| asked.head.second().to_owned());
        seen.push((target, answered.status, upstream));
    }
    let expected = cases.map(|(target, upstream)| (target, 200, Some(upstream.to_owned())));
    assert_eq!(seen, expected);
}

/// Python answers 500 to an address httpx refuses, and drops the newline of `/%0A`. The
/// native proxy answers 502 to every ASCII control character, and asks Vite nothing.
#[tokio::test]
async fn control_char_502() {
    let mut vite = Vite::start(v4(), Answer::Silent).await;
    for target in [
        "/%00",
        "/a%09b",
        "/%0A",
        "/a%0A",
        "/a%0D%0Ab",
        "/%1F",
        "/%7F",
        "/a%23%00",
        "/a%3F%00",
    ] {
        let answered = answer(ask(get(target), vite.port)).await;
        assert_eq!(answered.text(), UNAVAILABLE, "{target}");
    }
    assert!(
        vite.dials.try_recv().is_err(),
        "a refused target reached Vite"
    );
}

/// Any status is an answer, with its body (`_app_ui.py:268-272`).
#[tokio::test]
async fn status_relayed() {
    let cases = [
        ("200 OK", 200, "body"),
        ("201 Created", 201, "body"),
        ("204 No Content", 204, ""),
        ("299 Unassigned", 299, "body"),
        ("304 Not Modified", 304, ""),
        ("400 Bad Request", 400, "body"),
        ("404 Not Found", 404, "body"),
        ("500 Internal Server Error", 500, "body"),
        ("504 Outdated Optimize Dep", 504, "body"),
    ];
    let mut seen = Vec::new();
    for (line, _, body) in cases {
        let head = if body.is_empty() {
            line.to_owned()
        } else {
            format!("{line}\r\nContent-Length: {}", body.len())
        };
        let (answered, _) = exchange(get("/x"), &reply(&head, body.as_bytes())).await;
        seen.push((line, answered.status, answered.body));
    }
    assert_eq!(
        seen,
        cases.map(|(line, status, body)| (line, status, Bytes::from(body)))
    );
}

/// `_HOP_BY_HOP_HEADERS` (`_app_ui.py:34-45`) and the request's `Host` are dropped, and
/// nothing else: `Trailer`, `Proxy-Connection` and what `Connection` names are kept.
#[tokio::test]
async fn hop_by_hop_and_host_stripped() {
    let dropped = [
        ("keep-alive", "timeout=5"),
        ("proxy-authenticate", "Basic"),
        ("proxy-authorization", "Basic eDp5"),
        ("te", "trailers"),
        ("trailers", "x"),
        ("upgrade", "h2c"),
    ];
    let kept = [
        ("proxy-connection", "keep-alive"),
        ("trailer", "x-late"),
        ("x-named", "1"),
    ];
    let connection = [("connection", "x-named, upgrade")];
    let all = [&connection[..], &dropped, &kept].concat();

    let head: String = all[1..]
        .iter()
        .map(|(name, value)| format!("\r\n{name}: {value}"))
        .collect();
    let answer = format!(
        "HTTP/1.1 200 OK\r\nConnection: x-named, close\r\nContent-Length: 2{head}\r\n\r\nok"
    );
    let request = request("GET", "/x", &all, Body::empty());
    let (mut answered, asked) = exchange(request, answer.as_bytes()).await;
    assert_eq!(answered.status, 200);

    let mut upstream = upstream_headers(asked);
    let host = upstream.remove(0);
    assert!(
        host.0 == "host" && host.1.starts_with("localhost:"),
        "{host:?}"
    );
    assert_eq!(upstream, owned(&kept));

    answered.headers.sort();
    let expected = [&[("content-length", "2")], &kept[..]].concat();
    assert_eq!(answered.headers, owned(&expected));
}

#[tokio::test]
async fn cookie_authorization_origin_forwarded() {
    let headers = [
        ("accept", "text/css,*/*;q=0.1"),
        ("accept-encoding", "gzip, deflate, br, zstd"),
        ("authorization", "Bearer token"),
        ("cookie", "gobby_session=abc; theme=dark"),
        ("origin", "http://daemon.test"),
        ("user-agent", "browser/1"),
        ("x-empty", ""),
    ];
    let (answered, asked) = exchange(request("GET", "/x", &headers, Body::empty()), &ok()).await;
    assert_eq!(answered.status, 200);
    let mut upstream = upstream_headers(asked);
    upstream.retain(|(name, _)| name != "host");
    assert_eq!(upstream, owned(&headers));
}

/// httpx adds `Accept`, `Accept-Encoding` and `User-Agent` when the client sent none. The
/// native proxy adds nothing. Vite gets the address it listens on as `Host`.
#[tokio::test]
async fn no_headers_added() {
    let mut vite = Vite::start(v4(), Answer::Silent).await;
    let mut asked = ask(get("/x"), vite.port);
    let mut dial = reached(&mut vite, &mut asked).await;
    dial.stream.write_all(&ok()).await.expect("answer");
    assert_eq!(answer(asked).await.status, 200);

    let host = format!("localhost:{}", vite.port);
    let asked = Asked {
        head: dial.request,
        body: Vec::new(),
    };
    assert_eq!(upstream_headers(Some(asked)), owned(&[("host", &host)]));
}

/// `_proxied_request_headers` builds a dict (`_app_ui.py:222-227`), so the last value stands.
#[tokio::test]
async fn repeated_request_header_last_value() {
    let headers = [
        ("accept", "text/html"),
        ("cookie", "a=1"),
        ("accept", "*/*"),
        ("cookie", "b=2"),
    ];
    let (answered, asked) = exchange(request("GET", "/x", &headers, Body::empty()), &ok()).await;
    assert_eq!(answered.status, 200);
    let mut upstream = upstream_headers(asked);
    upstream.retain(|(name, _)| name != "host");
    assert_eq!(upstream, owned(&[("accept", "*/*"), ("cookie", "b=2")]));
}

/// Python answers 500 to such a header and asks Vite nothing. The native proxy relays it.
#[tokio::test]
async fn non_ascii_request_header_relayed() {
    let mut request = get("/x");
    let value = HeaderValue::from_bytes(b"caf\xe9 \xc3\xa9").expect("a header value");
    request.headers_mut().insert("x-name", value);
    let (answered, asked) = exchange(request, &ok()).await;
    assert_eq!(answered.status, 200);
    let asked = asked.expect("Vite was asked");
    assert_eq!(asked.head.get("x-name"), Some("caf\u{e9} \u{c3}\u{a9}"));
}

/// `Headers.items` joins repeated headers with a comma and a space (`httpx/_models.py`), and
/// `_proxied_response_headers` reads the answer through it (`_app_ui.py:218-219`). A repeated
/// `Content-Length` is one already when httpx gets it (`h11/_headers.py`,
/// `normalize_and_validate`).
#[tokio::test]
async fn repeated_headers_joined() {
    let head = "200 OK\r\nVary: Origin\r\nSet-Cookie: a=1; Path=/\r\nX-Empty:\r\n\
                VARY: Accept\r\nSet-Cookie: b=2\r\nContent-Length: 2\r\nContent-Length: 2";
    let (mut answered, _) = exchange(get("/x"), &reply(head, b"ok")).await;
    answered.headers.sort();
    let expected = [
        ("content-length", "2"),
        ("set-cookie", "a=1; Path=/, b=2"),
        ("vary", "Origin, Accept"),
        ("x-empty", ""),
    ];
    assert_eq!(
        (answered.status, answered.headers),
        (200, owned(&expected)),
        "a repeated header"
    );
}

/// httpx reads all headers of an answer as UTF-8 when all of them are, and else as Latin-1
/// (`Headers.encoding`, `httpx/_models.py:167-190`). Starlette writes them as Latin-1, and what that
/// cannot hold is an unhandled error (`src/gobby/servers/exception_handlers.py:123-145`).
#[tokio::test]
async fn non_ascii_response_headers_read_as_httpx_reads_them() {
    type Case = (
        &'static [u8],
        u16,
        Option<&'static str>,
        Option<&'static str>,
        &'static str,
    );
    let error = r#"{"status":"error","message":"Internal server error","error_logged":true}"#;
    let cases: [Case; 4] = [
        (
            b"caf\xe9\r\nX-B: 1",
            200,
            Some("caf\u{e9}"),
            Some("1"),
            "ok",
        ),
        (
            b"caf\xc3\xa9\r\nX-B: 1",
            200,
            Some("caf\u{e9}"),
            Some("1"),
            "ok",
        ),
        (
            b"caf\xc3\xa9\r\nX-B: \xe9",
            200,
            Some("caf\u{c3}\u{a9}"),
            Some("\u{e9}"),
            "ok",
        ),
        (b"\xe2\x98\x83\r\nX-B: 1", 500, None, None, error),
    ];
    for (values, status, first, second, body) in cases {
        let parts: [&[u8]; 3] = [
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\nX-A: ",
            values,
            b"\r\n\r\nok",
        ];
        let (answered, _) = exchange(get("/x"), &parts.concat()).await;
        assert_eq!(
            (
                answered.status,
                answered.get("x-a"),
                answered.get("x-b"),
                &*String::from_utf8_lossy(&answered.body)
            ),
            (status, first, second, body),
            "X-A: {}",
            values.escape_ascii()
        );
    }
}

/// Python's one shared client keeps Vite's cookies and sends them with later requests, of
/// other browsers too. The native proxy keeps none.
#[tokio::test]
async fn no_cookie_carried_to_a_later_request() {
    let mut vite = Vite::start(v4(), Answer::Silent).await;
    let mut cookies = Vec::new();
    for _ in 0..2 {
        let mut asked = ask(get("/x"), vite.port);
        let mut dial = reached(&mut vite, &mut asked).await;
        let answer_with_cookie = reply(
            "200 OK\r\nSet-Cookie: vite=1; Path=/\r\nContent-Length: 2",
            b"ok",
        );
        dial.stream
            .write_all(&answer_with_cookie)
            .await
            .expect("answer");
        let answered = answer(asked).await;
        assert_eq!(answered.get("set-cookie"), Some("vite=1; Path=/"));
        cookies.push(dial.request.get("cookie").map(str::to_owned));
    }
    assert_eq!(cookies, [None, None]);
}

/// Starlette sends the buffered body with its own length where Vite named none, also for
/// `HEAD`, whose body is empty, but not with 204 and 304 (`starlette/responses.py:58-76`).
#[tokio::test]
async fn answer_framing() {
    let cases = [
        (
            "GET",
            reply(
                "200 OK\r\nTransfer-Encoding: chunked",
                b"3\r\nabc\r\n0\r\n\r\n",
            ),
            200,
            Some("3"),
            "abc",
        ),
        (
            "GET",
            reply("200 OK", b"to the end"),
            200,
            Some("10"),
            "to the end",
        ),
        (
            "HEAD",
            reply("200 OK\r\nContent-Length: 1234", b""),
            200,
            Some("1234"),
            "",
        ),
        (
            "HEAD",
            reply("200 OK\r\nTransfer-Encoding: chunked", b""),
            200,
            Some("0"),
            "",
        ),
        ("GET", reply("204 No Content", b""), 204, None, ""),
        (
            "GET",
            reply("304 Not Modified\r\nETag: a", b""),
            304,
            None,
            "",
        ),
    ];
    for (method, reply, status, length, body) in cases {
        let request = request(method, "/x", &[], Body::empty());
        let (answered, _) = exchange(request, &reply).await;
        assert_eq!(
            (
                answered.status,
                answered.get("content-length"),
                answered.get("transfer-encoding"),
                &answered.body[..]
            ),
            (status, length, None, body.as_bytes()),
            "{method}, Vite answers {}",
            reply.escape_ascii()
        );
    }
}

/// httpx decodes a compressed body and Python still labels it as compressed. The native
/// proxy relays the bytes as they are.
#[tokio::test]
async fn compressed_response_relayed_byte_for_byte() {
    // `gzip.compress(b"export default 1", mtime=0)`.
    let gzip = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x02\xff\x4b\xad\x28\xc8\x2f\x2a\x51\x48\x49\
                 \x4d\x4b\x2c\xcd\x29\x51\x30\x04\x00\x4c\x94\x67\x09\x10\x00\x00\x00";
    let length = gzip.len().to_string();
    let chunks = [
        format!("{:x}\r\n", gzip.len()).as_bytes(),
        gzip,
        b"\r\n0\r\n\r\n",
    ]
    .concat();
    let framings = [
        (format!("Content-Length: {length}"), gzip.to_vec()),
        ("Transfer-Encoding: chunked".to_owned(), chunks),
    ];
    for (framing, body) in framings {
        let head = format!("200 OK\r\nContent-Encoding: gzip\r\n{framing}");
        let headers = [("accept-encoding", "gzip")];
        let request = request("GET", "/x", &headers, Body::empty());
        let (answered, _) = exchange(request, &reply(&head, &body)).await;
        assert_eq!(
            (
                answered.status,
                answered.get("content-encoding"),
                answered.get("content-length"),
                &answered.body[..]
            ),
            (200, Some("gzip"), Some(length.as_str()), &gzip[..]),
            "{framing}"
        );
    }
}

/// `follow_redirects=False` (`_app_ui.py:239`).
#[tokio::test]
async fn no_redirect_followed() {
    let mut elsewhere = Vite::start(v4(), Answer::Write(String::new())).await;
    let location = format!("http://localhost:{}/y", elsewhere.port);
    let head = format!("302 Found\r\nLocation: {location}\r\nContent-Length: 0");
    let (answered, _) = exchange(get("/x"), &reply(&head, b"")).await;
    assert_eq!(
        (answered.status, answered.get("location")),
        (302, Some(location.as_str()))
    );
    assert!(
        elsewhere.dials.try_recv().is_err(),
        "the redirect was followed"
    );
}

/// Set in the child process of `no_env_proxy`.
const PROXIED_CHILD: &str = "GOBBY_DEV_PROXY_TEST_CHILD";

/// httpx would send the request through a proxy the environment names. The native proxy
/// goes to the dev server itself.
#[tokio::test]
async fn no_env_proxy() {
    if std::env::var_os(PROXIED_CHILD).is_some() {
        let (answered, asked) = exchange(get("/x"), &ok()).await;
        assert_eq!((answered.status, &answered.body[..]), (200, &b"ok"[..]));
        assert_eq!(asked.expect("Vite was asked").head.second(), "/x");
        return;
    }

    let proxy = std::net::TcpListener::bind((v4(), 0)).expect("bind a proxy");
    proxy.set_nonblocking(true).expect("a nonblocking listener");
    let address = format!("http://{}", proxy.local_addr().expect("its address"));
    let mut child = Command::new(std::env::current_exe().expect("test binary path"));
    child
        .args([
            "--exact",
            "ui_serving::tests::dev_proxy::no_env_proxy",
            "--nocapture",
        ])
        .env(PROXIED_CHILD, "1")
        .env_remove("NO_PROXY")
        .env_remove("no_proxy");
    for name in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
        child.env(name, &address);
    }
    let output = child.output().expect("child test runs");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{error}");
    let dialled = proxy.accept().map_err(|error| error.kind());
    assert!(
        matches!(dialled, Err(io::ErrorKind::WouldBlock)),
        "the environment's proxy was dialled: {dialled:?}"
    );
}

/// `localhost` is either loopback address, and Vite may listen on one of them alone.
#[tokio::test]
async fn vite_reached_on_either_loopback_address() {
    for ip in [v4(), IpAddr::V6(Ipv6Addr::LOCALHOST)] {
        let written = String::from_utf8(ok()).expect("an ASCII answer");
        let vite = Vite::start(ip, Answer::Write(written)).await;
        let answered = answer(ask(get("/x"), vite.port)).await;
        assert_eq!(
            (answered.status, &answered.body[..]),
            (200, &b"ok"[..]),
            "Vite on {ip}"
        );
    }
}

/// A client that leaves during its upload is `ClientDisconnect`, which answers 499 with no
/// body (`_app_ui.py:261-263`). Vite's connection ends with the upload cut off, so it cannot
/// take the part it has for the whole.
#[tokio::test]
async fn client_disconnect_499() {
    for framing in [&[("content-length", "100")][..], &[]] {
        let mut vite = Vite::start(v4(), Answer::Silent).await;
        let (client, body) = upload();
        let mut asked = ask(request("POST", "/upload", framing, body), vite.port);
        send(&client, "first part");
        let mut dial = reached(&mut vite, &mut asked).await;
        let mut seen = Vec::new();
        while !seen.ends_with(b"first part") {
            let byte = within("the first part", dial.stream.read_u8()).await;
            seen.push(byte.expect("the first part"));
        }

        client
            .send(Err(io::ErrorKind::ConnectionReset.into()))
            .expect("the proxy still reads the upload");
        let answered = answer(asked).await;
        assert_eq!(
            (answered.status, &answered.body[..]),
            (499, &b""[..]),
            "{framing:?}"
        );

        let mut rest = Vec::new();
        // A reset ends the connection as well as an orderly end does.
        let _ = within("the end", dial.stream.read_to_end(&mut rest)).await;
        assert!(
            rest.is_empty() || rest == b"\r\n",
            "{framing:?}: Vite got {} too",
            rest.escape_ascii()
        );
    }
}

/// A connection nobody takes is `httpx.ConnectError` (`_app_ui.py:264-266`).
#[tokio::test]
async fn upstream_down_502() {
    let unbound = {
        let listener = TcpListener::bind((v4(), 0)).await.expect("bind");
        listener.local_addr().expect("address").port()
    };
    let answered = answer(ask(get("/x"), unbound)).await;
    assert_eq!(answered.text(), UNAVAILABLE);
}

/// The answer is read to its end before the client gets any of it (`_app_ui.py:268-272`), so
/// one that breaks off is an error like one that is not HTTP.
#[tokio::test]
async fn broken_answer_502() {
    let cases = [
        ("no answer", Vec::new()),
        ("no HTTP", b"nonsense\r\n\r\n".to_vec()),
        (
            "a switch nobody asked for",
            reply("101 Switching Protocols", b""),
        ),
        (
            "a short body",
            reply("200 OK\r\nContent-Length: 10", b"short"),
        ),
        (
            "a missing chunk",
            reply("200 OK\r\nTransfer-Encoding: chunked", b"3\r\nabc\r\n"),
        ),
    ];
    for (case, reply) in cases {
        let (answered, _) = exchange(get("/x"), &reply).await;
        assert_eq!(answered.text(), UNAVAILABLE, "{case}");
    }
}

/// The head of an answer has no limit but its size, 100 KiB (`MAX_INCOMPLETE_EVENT_SIZE`,
/// `httpcore/_async/http11.py:45`).
#[tokio::test]
async fn answer_head_up_to_100_kib() {
    let many: String = (0..1000).map(|n| format!("X-{n}: 1\r\n")).collect();
    let long = format!("X-Long: {}\r\n", "x".repeat(99 * 1024));
    for headers in [many, long] {
        let head = format!("200 OK\r\n{headers}Content-Length: 2");
        let (answered, _) = exchange(get("/x"), &reply(&head, b"ok")).await;
        let relayed = answered.headers.len() - 1;
        assert_eq!((answered.status, relayed), (200, headers.lines().count()));
    }

    let mut vite = Vite::start(v4(), Answer::Silent).await;
    let mut asked = ask(get("/x"), vite.port);
    let mut dial = reached(&mut vite, &mut asked).await;
    let start = b"HTTP/1.1 200 OK\r\nX-Long: ";
    dial.stream.write_all(start).await.expect("answer");
    within("the end of an endless head", async {
        while dial.stream.write_all(&[b'x'; 1024]).await.is_ok() {}
    })
    .await;
    assert_eq!(answer(asked).await.text(), UNAVAILABLE);
}

const CHUNK: usize = 1 << 16;

/// A body of `chunks` chunks that the client has ready at once, and how many were taken.
fn ready(chunks: usize) -> (Arc<AtomicUsize>, Body) {
    let taken = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&taken);
    let chunk = Bytes::from(vec![b'x'; CHUNK]);
    let chunks = (0..chunks).map(move |_| {
        counter.fetch_add(1, Ordering::Relaxed);
        Ok::<_, Infallible>(chunk.clone())
    });
    (taken, Body::from_stream(stream::iter(chunks)))
}

/// Waits until the proxy takes no more of a `ready` body, and gives how much it took.
async fn stalled(taken: &AtomicUsize) -> usize {
    within("a stall", async {
        let mut last = 0;
        loop {
            sleep(Duration::from_millis(200)).await;
            let now = taken.load(Ordering::Relaxed);
            if now > 0 && now == last {
                return now;
            }
            last = now;
        }
    })
    .await
}

/// Lets the proxy get to its next wait, so that its timer runs before the clock is moved.
async fn settle() {
    sleep(Duration::from_millis(100)).await;
}

/// Vite hangs up in the middle of an upload. httpcore then looks for an answer
/// (`httpcore/_async/http11.py:89-95`), but the broken connection gives httpx none, also when
/// Vite sent one before: httpx raises `ReadError`.
#[tokio::test]
async fn vite_gone_during_an_upload_502() {
    for early in [
        Vec::new(),
        reply("413 Too Large\r\nContent-Length: 2", b"no"),
    ] {
        let mut vite = Vite::start(v4(), Answer::Silent).await;
        let (_, body) = ready(512);
        let mut asked = ask(request("POST", "/upload", &[], body), vite.port);
        let mut dial = reached(&mut vite, &mut asked).await;
        dial.stream.write_all(&early).await.expect("answer early");
        drop(dial);
        assert_eq!(
            answer(asked).await.text(),
            UNAVAILABLE,
            "after {}",
            early.escape_ascii()
        );
    }
}

/// httpx's one client opens 100 connections at most, and a request beyond them waits 30 s for
/// one (`httpx/_config.py:247`, `httpcore/_async/connection_pool.py`). The tests run in
/// processes of their own, so the 99 taken here are no other test's.
#[tokio::test]
async fn request_beyond_100_connections_waits_30s_for_one() {
    assert_eq!(dev_proxy::CONNECTIONS.available_permits(), 100);
    let _others = dev_proxy::CONNECTIONS
        .try_acquire_many(99)
        .expect("99 other connections");
    let mut vite = Vite::start(v4(), Answer::Silent).await;
    let (client, body) = upload();
    let mut last = ask(request("POST", "/last", &[], body), vite.port);
    let mut dial = reached(&mut vite, &mut last).await;

    let before = Instant::now();
    let refused = ask(get("/refused"), vite.port);
    settle().await;
    skip(29).await;
    assert_eq!(answer(refused).await.text(), UNAVAILABLE);
    assert_waited(before, 30..=30);

    let mut waiting = ask(get("/waiting"), vite.port);
    settle().await;
    assert!(vite.dials.try_recv().is_err(), "a connection too many");
    drop(client);
    dial.stream.write_all(&ok()).await.expect("answer the last");
    assert_eq!(answer(last).await.status, 200);

    let mut dial = reached(&mut vite, &mut waiting).await;
    assert_eq!(dial.request.second(), "/waiting");
    dial.stream.write_all(&ok()).await.expect("answer the next");
    assert_eq!(answer(waiting).await.status, 200);
}

/// `httpx.AsyncClient(timeout=30.0)` (`_app_ui.py:239`) bounds each read: the wait for the
/// head, and each wait for more of the body.
#[tokio::test]
async fn silent_vite_502_after_30s() {
    for part in ["", "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort"] {
        let mut vite = Vite::start(v4(), Answer::Silent).await;
        let before = Instant::now();
        let mut asked = ask(get("/x"), vite.port);
        let mut dial = reached(&mut vite, &mut asked).await;
        dial.stream.write_all(part.as_bytes()).await.expect("send");
        settle().await;
        skip(29).await;
        let answered = answer(asked).await;
        assert_eq!(answered.text(), UNAVAILABLE, "silent after {part:?}");
        assert_waited(before, 30..=30);
    }
}

/// The 30 s are for one read, not for the whole answer.
#[tokio::test]
async fn slow_answer_relayed() {
    let mut vite = Vite::start(v4(), Answer::Silent).await;
    let before = Instant::now();
    let mut asked = ask(get("/x"), vite.port);
    let mut dial = reached(&mut vite, &mut asked).await;
    let parts = [
        "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n",
        "first",
        "later",
    ];
    for part in parts {
        settle().await;
        skip(25).await;
        dial.stream.write_all(part.as_bytes()).await.expect("send");
    }
    let answered = answer(asked).await;
    assert_eq!(
        (answered.status, &answered.body[..]),
        (200, &b"firstlater"[..])
    );
    assert_waited(before, 75..=75);
}

/// The same 30 s bound each write (`httpcore/_async/http11.py`, `_send_request_body`). The
/// client has more to send and Vite takes none of it.
#[tokio::test]
async fn write_stalled_for_30s_502() {
    const CHUNKS: usize = 1024;
    let mut vite = Vite::start(v4(), Answer::Silent).await;
    let before = Instant::now();
    let (taken, body) = ready(CHUNKS);
    let mut asked = ask(request("POST", "/upload", &[], body), vite.port);
    // Held open: the proxy must not see Vite hang up.
    let _open = reached(&mut vite, &mut asked).await;
    let held = stalled(&taken).await;
    assert!(held < CHUNKS, "the proxy took the whole body ahead of Vite");
    skip(29).await;
    assert_eq!(answer(asked).await.text(), UNAVAILABLE);
    assert_waited(before, 30..=30);
}

/// No timer runs while the proxy waits for the client, and the one for Vite's answer starts
/// after the upload.
#[tokio::test]
async fn slow_client_not_cut_off() {
    let mut vite = Vite::start(v4(), Answer::Silent).await;
    let before = Instant::now();
    let (client, body) = upload();
    let headers = [("content-length", "9")];
    let mut asked = ask(request("POST", "/upload", &headers, body), vite.port);
    send(&client, "one");
    let mut dial = reached(&mut vite, &mut asked).await;
    for part in ["two", "end"] {
        settle().await;
        skip(35).await;
        // A proxy that gave up has dropped the upload. Its answer below says so.
        let _ = client.send(Ok(part.into()));
    }
    drop(client);
    let body = within("the upload", read_body(&mut dial)).await;
    assert_eq!(body.expect("the whole upload"), b"onetwoend");
    settle().await;
    skip(25).await;
    dial.stream.write_all(&ok()).await.expect("answer");
    assert_eq!(answer(asked).await.status, 200);
    assert_waited(before, 95..=95);
}

/// Each write that Vite takes starts the 30 s again, however long the upload is.
#[tokio::test]
async fn slow_vite_not_cut_off() {
    const CHUNKS: usize = 512;
    const ROUND: usize = 4 << 20;
    let length = (CHUNKS * CHUNK).to_string();
    let mut vite = Vite::start(v4(), Answer::Silent).await;
    let before = Instant::now();
    let (taken, body) = ready(CHUNKS);
    let headers = [("content-length", length.as_str())];
    let mut asked = ask(request("POST", "/upload", &headers, body), vite.port);
    let mut dial = reached(&mut vite, &mut asked).await;
    let mut seen = Vec::new();
    for round in 0..3 {
        let held = stalled(&taken).await;
        assert!(held < CHUNKS, "round {round} began with no write waiting");
        skip(25).await;
        within("a round", read_part(&mut dial.stream, ROUND, &mut seen))
            .await
            .expect("the upload goes on");
    }
    let rest = CHUNKS * CHUNK - seen.len();
    within("the rest", read_part(&mut dial.stream, rest, &mut seen))
        .await
        .expect("the whole upload");
    dial.stream.write_all(&ok()).await.expect("answer");
    assert_eq!(answer(asked).await.status, 200);
    assert_waited(before, 75..=75);
}

/// httpcore sends the whole request before it reads the answer (`httpcore/_async/http11.py`,
/// `handle_async_request`). An answer that comes early neither cuts the upload off nor
/// reaches the client before the upload ends.
#[tokio::test]
async fn early_answer_waits_for_the_upload() {
    let mut vite = Vite::start(v4(), Answer::Silent).await;
    let (client, body) = upload();
    let headers = [("content-length", "10")];
    let mut asked = ask(request("POST", "/upload", &headers, body), vite.port);
    send(&client, "first");
    let mut dial = reached(&mut vite, &mut asked).await;
    let mut seen = Vec::new();
    within("the first part", read_part(&mut dial.stream, 5, &mut seen))
        .await
        .expect("the first part");
    dial.stream
        .write_all(b"HTTP/1.1 413 Content Too Large\r\nContent-Length: 2\r\n\r\nno")
        .await
        .expect("answer early");
    let early = timeout(Duration::from_millis(200), &mut asked).await;
    assert!(
        early.is_err(),
        "answered before the upload ended: {early:?}"
    );

    send(&client, "later");
    drop(client);
    within("the rest", read_part(&mut dial.stream, 5, &mut seen))
        .await
        .expect("the rest of the upload");
    assert_eq!(seen, b"firstlater");
    let answered = answer(asked).await;
    assert_eq!((answered.status, &answered.body[..]), (413, &b"no"[..]));
}
