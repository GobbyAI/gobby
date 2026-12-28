//! The HMR proxy between a raw client and a raw stub of the dev server.
//!
//! The expected values are what `_proxy_websocket` and `_mount_vite_hmr_proxy`
//! (`src/gobby/servers/_app_ui.py:91-200`) answer behind the daemon's uvicorn 0.40.0
//! protocol, dialling with websockets 16.0. Both ends are plain sockets here, so no
//! library between them hides a header or refuses a handshake Python allows.

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use axum::body::Body;
use futures_util::{SinkExt, StreamExt};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::Frame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{CloseCode, Data, OpCode};
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role};

use crate::ui_serving::hmr;

type Socket = WebSocketStream<TcpStream>;

/// How long a step may take before the test gives up on it, past every timer of the proxy.
const GUARD: Duration = Duration::from_secs(60);
/// `max_size` of `websockets.connect` (websockets 16.0), which Python leaves at its default.
const VITE_MESSAGE_LIMIT: usize = 1 << 20;
/// `ws_max_size` of `uvicorn.Config` (uvicorn 0.40.0), which the daemon leaves at its default.
const CLIENT_MESSAGE_LIMIT: usize = 16 << 20;

pub(super) async fn within<T>(step: &str, future: impl Future<Output = T>) -> T {
    match tokio::time::timeout(GUARD, future).await {
        Ok(value) => value,
        Err(_) => panic!("{step} did not finish within {GUARD:?}"),
    }
}

/// One HTTP/1.1 head, split into its first line and its headers.
#[derive(Debug)]
pub(super) struct Head {
    pub(super) line: String,
    pub(super) headers: Vec<(String, String)>,
}

impl Head {
    /// Reads up to the blank line and no further, so what follows stays in the socket. Each
    /// byte is one character.
    async fn read(stream: &mut TcpStream) -> Head {
        let mut text = String::new();
        while !text.ends_with("\r\n\r\n") {
            text.push(char::from(
                stream.read_u8().await.expect("a whole HTTP head"),
            ));
        }
        let mut lines = text.trim_end().split("\r\n");
        let line = lines.next().expect("a first line").to_owned();
        let headers = lines
            .map(|line| {
                let (name, value) = line.split_once(':').expect("a header line");
                (name.to_ascii_lowercase(), value.trim().to_owned())
            })
            .collect();
        Head { line, headers }
    }

    pub(super) fn get(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// Every subprotocol named, whatever number of headers carries them.
    fn protocols(&self) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(key, _)| key == "sec-websocket-protocol")
            .flat_map(|(_, value)| value.split(','))
            .map(str::trim)
            .collect()
    }

    /// The second word of the first line: a request's target or a response's status.
    pub(super) fn second(&self) -> &str {
        self.line.split(' ').nth(1).expect("a second word")
    }
}

/// What the stub dev server does with a connection once it has read the request.
#[derive(Clone)]
pub(super) enum Answer {
    /// Accepts, choosing this subprotocol.
    Accept(Option<&'static str>),
    /// Writes this and nothing else, with the proof of the request's key for `{accept}`.
    Write(String),
    /// Keeps the connection open and never answers.
    Silent,
}

/// One connection the proxy opened to the stub, with its request already read.
pub(super) struct Dial {
    pub(super) request: Head,
    pub(super) stream: TcpStream,
}

impl Dial {
    async fn socket(self) -> Socket {
        WebSocketStream::from_raw_socket(self.stream, Role::Server, None).await
    }
}

pub(super) struct Vite {
    pub(super) port: u16,
    pub(super) dials: mpsc::UnboundedReceiver<Dial>,
}

const PORT_ATTEMPTS: usize = 16;

fn vite_socket(ip: IpAddr) -> TcpSocket {
    check_opposite_loopback(bind_loopback(ip, 0).expect("bind a Vite fixture port"))
}

fn check_opposite_loopback(mut primary: TcpSocket) -> TcpSocket {
    let mut retries = PORT_ATTEMPTS - 1;
    loop {
        let address = primary.local_addr().expect("the Vite fixture address");
        let opposite_ip = if address.is_ipv4() { v6() } else { v4() };
        // Release the probe before the proxy dials. Darwin times out on bound, unlistened
        // sockets. An unrelated listener can still claim the released address after this check.
        match bind_loopback(opposite_ip, address.port()) {
            Ok(_) => return primary,
            Err(error) if opposite_ip.is_ipv6() && ipv6_unavailable(&error) => return primary,
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                assert!(
                    retries > 0,
                    "could not find a free Vite fixture port on both loopbacks after {PORT_ATTEMPTS} attempts"
                );
                retries -= 1;
                primary = bind_loopback(address.ip(), 0).expect("bind another Vite fixture port");
            }
            Err(error) => panic!("probe Vite fixture port on {opposite_ip}: {error}"),
        }
    }
}

pub(super) fn unused_vite_port() -> u16 {
    vite_socket(v4())
        .local_addr()
        .expect("the unused Vite fixture address")
        .port()
}

pub(super) async fn assert_unused_vite_port(port: u16) {
    for ip in available_loopbacks() {
        assert_loopback_refuses(ip, port).await;
    }
}

async fn assert_loopback_refuses(ip: IpAddr, port: u16) {
    let refused = tokio::time::timeout(Duration::from_secs(1), TcpStream::connect((ip, port)))
        .await
        .expect("the unused Vite fixture address should refuse promptly")
        .expect_err("a listener took the unused Vite fixture address");
    assert_eq!(
        refused.kind(),
        io::ErrorKind::ConnectionRefused,
        "{ip}:{port}"
    );
}

fn bind_loopback(ip: IpAddr, port: u16) -> io::Result<TcpSocket> {
    let socket = if ip.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    socket.bind(SocketAddr::new(ip, port))?;
    Ok(socket)
}

fn ipv6_unavailable(error: &io::Error) -> bool {
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::EAFNOSUPPORT) {
        return true;
    }
    matches!(
        error.kind(),
        io::ErrorKind::AddrNotAvailable | io::ErrorKind::Unsupported
    )
}

impl Vite {
    pub(super) async fn start(ip: IpAddr, answer: Answer) -> Vite {
        Self::serve(vite_socket(ip), answer)
    }

    fn serve(socket: TcpSocket, answer: Answer) -> Vite {
        let listener = socket.listen(128).expect("listen on the stub Vite port");
        let port = listener.local_addr().expect("the stub's address").port();
        let (seen, dials) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let request = Head::read(&mut stream).await;
                let key = request.get("sec-websocket-key").unwrap_or_default();
                let accept = derive_accept_key(key.as_bytes());
                let reply = match &answer {
                    Answer::Accept(protocol) => {
                        let chosen = protocol.map_or_else(String::new, |chosen| {
                            format!("Sec-WebSocket-Protocol: {chosen}\r\n")
                        });
                        format!(
                            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
                             Connection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n{chosen}\r\n"
                        )
                    }
                    Answer::Write(text) => text.replace("{accept}", &accept),
                    Answer::Silent => String::new(),
                };
                stream
                    .write_all(reply.as_bytes())
                    .await
                    .expect("answer the proxy");
                if seen.send(Dial { request, stream }).is_err() {
                    break;
                }
            }
        });
        Vite { port, dials }
    }

    pub(super) async fn dialled(&mut self) -> Dial {
        within("the dial to Vite", self.dials.recv())
            .await
            .expect("the stub Vite still listens")
    }
}

pub(super) fn v4() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

fn v6() -> IpAddr {
    IpAddr::V6(Ipv6Addr::LOCALHOST)
}

pub(super) fn available_loopbacks() -> impl Iterator<Item = IpAddr> {
    let ipv6 = match bind_loopback(v6(), 0) {
        Ok(_) => Some(v6()),
        Err(error) if ipv6_unavailable(&error) => None,
        Err(error) => panic!("probe IPv6 loopback: {error}"),
    };
    std::iter::once(v4()).chain(ipv6)
}

#[tokio::test]
async fn vite_avoids_a_port_occupied_on_the_other_loopback() {
    if available_loopbacks().count() == 1 {
        return;
    }
    for (primary_ip, opposite_ip) in [(v4(), v6()), (v6(), v4())] {
        let (primary, occupied) = bind_same_port(primary_ip, opposite_ip).await;
        let occupied_port = occupied.local_addr().expect("the occupied address").port();
        let vite = Vite::serve(check_opposite_loopback(primary), Answer::Silent);
        assert_ne!(
            vite.port, occupied_port,
            "{primary_ip} reused the opposite family's port"
        );
        assert_loopback_refuses(opposite_ip, vite.port).await;
    }
}

async fn bind_same_port(primary_ip: IpAddr, opposite_ip: IpAddr) -> (TcpSocket, TcpListener) {
    for _ in 0..PORT_ATTEMPTS {
        let opposite = TcpListener::bind((opposite_ip, 0))
            .await
            .expect("bind the opposite-family collision fixture");
        let occupied = opposite.local_addr().expect("the occupied address").port();
        match bind_loopback(primary_ip, occupied) {
            Ok(primary) => return (primary, opposite),
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => continue,
            Err(error) => panic!("bind the primary-family collision fixture: {error}"),
        }
    }
    panic!("could not arrange a port occupied on both loopback addresses");
}

/// Serves the proxy alone on a loopback port, each connection with upgrades. The requests
/// run in spawned tasks, so the proxy's future must be `Send`, as a route family's is.
async fn daemon(ui_port: u16) -> SocketAddr {
    let listener = TcpListener::bind((v4(), 0)).await.expect("bind the proxy");
    let address = listener.local_addr().expect("the proxy's address");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let service = service_fn(
                move |request: hyper::Request<hyper::body::Incoming>| async move {
                    Ok::<_, Infallible>(hmr::proxy(request.map(Body::new), ui_port).await)
                },
            );
            tokio::spawn(
                http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .with_upgrades(),
            );
        }
    });
    address
}

/// Sends `target` and `headers` as they are, and reads the response head.
async fn request(address: SocketAddr, target: &str, headers: &[(&str, &str)]) -> (Head, TcpStream) {
    let mut stream = TcpStream::connect(address).await.expect("reach the proxy");
    let mut text = format!("GET {target} HTTP/1.1\r\nHost: daemon.test\r\n");
    for (name, value) in headers {
        text.push_str(&format!("{name}: {value}\r\n"));
    }
    text.push_str("\r\n");
    stream
        .write_all(text.as_bytes())
        .await
        .expect("send the request");
    let head = within("the proxy's answer", Head::read(&mut stream)).await;
    (head, stream)
}

const UPGRADE: [(&str, &str); 4] = [
    ("Upgrade", "websocket"),
    ("Connection", "Upgrade"),
    ("Sec-WebSocket-Version", "13"),
    ("Sec-WebSocket-Key", "AAAAAAAAAAAAAAAAAAAAAA=="),
];

/// A WebSocket handshake with the proxy for `ui_port`, with `headers` added.
async fn handshake(ui_port: u16, target: &str, headers: &[(&str, &str)]) -> (Head, TcpStream) {
    let all = [&UPGRADE, headers].concat();
    request(daemon(ui_port).await, target, &all).await
}

/// An open relay: the browser's socket, and the stub's unread end of the other leg.
async fn relay() -> (Socket, Dial) {
    let mut vite = Vite::start(v4(), Answer::Accept(None)).await;
    let (response, stream) = handshake(vite.port, "/__vite_hmr", &[]).await;
    assert_eq!(response.second(), "101", "the client handshake");
    let client = WebSocketStream::from_raw_socket(stream, Role::Client, None).await;
    (client, vite.dialled().await)
}

async fn send(socket: &mut Socket, messages: impl IntoIterator<Item = Message>) {
    for message in messages {
        within("a send", socket.send(message))
            .await
            .expect("send a frame");
    }
}

/// The next `count` messages, control frames included.
async fn receive(socket: &mut Socket, count: usize) -> Vec<Message> {
    let mut messages = Vec::new();
    while messages.len() < count {
        match within("the next frame", socket.next()).await {
            Some(Ok(message)) => messages.push(message),
            end => panic!("after {messages:?} the socket gave {end:?}"),
        }
    }
    messages
}

/// Everything up to the end of the connection, which must come.
async fn drain(mut socket: Socket) -> Vec<Message> {
    within("the end of the connection", async {
        let mut messages = Vec::new();
        while let Some(Ok(message)) = socket.next().await {
            messages.push(message);
        }
        messages
    })
    .await
}

fn closed(code: u16, reason: &'static str) -> Message {
    Message::Close(Some(CloseFrame {
        code: CloseCode::from(code),
        reason: reason.into(),
    }))
}

/// One binary message of `first + last` bytes in two frames.
fn two_frames(first: usize, last: usize) -> [Message; 2] {
    [
        Message::Frame(Frame::message(
            vec![b'x'; first],
            OpCode::Data(Data::Binary),
            false,
        )),
        Message::Frame(Frame::message(
            vec![b'x'; last],
            OpCode::Data(Data::Continue),
            true,
        )),
    ]
}

/// The status of a refused handshake and the two headers that describe its body.
fn refusal(head: &Head) -> (&str, Option<&str>, Option<&str>) {
    (
        head.second(),
        head.get("content-type"),
        head.get("content-length"),
    )
}

const FORBIDDEN: (&str, Option<&str>, Option<&str>) =
    ("403", Some("text/plain; charset=utf-8"), Some("0"));

/// The backend is dialled before the client is accepted (`_app_ui.py:113-114`), so its
/// failure closes an unaccepted socket (`:170-176`), which uvicorn answers with an empty
/// 403 (`websockets_sansio_impl.py:322-336`). A backend that answers no upgrade fails too.
#[tokio::test]
async fn upstream_down_handshake_403_empty() {
    let port = unused_vite_port();
    let proxy = daemon(port).await;
    let headers = [
        UPGRADE.as_slice(),
        &[("Sec-WebSocket-Protocol", "vite-hmr")],
    ]
    .concat();
    assert_unused_vite_port(port).await;
    let (head, _stream) = request(proxy, "/__vite_hmr", &headers).await;
    assert_eq!(refusal(&head), FORBIDDEN, "nothing listens: {head:?}");

    let answer = "HTTP/1.1 400 Bad Request\r\nContent-Length: 3\r\n\r\nbad";
    let vite = Vite::start(v4(), Answer::Write(answer.to_owned())).await;
    let (head, _stream) = handshake(vite.port, "/__vite_hmr", &[]).await;
    assert_eq!(refusal(&head), FORBIDDEN, "Vite answers 400: {head:?}");
}

/// uvicorn refuses a handshake without a key before the route runs, so Vite sees nothing.
#[tokio::test]
async fn malformed_client_handshake_400_without_a_dial() {
    let mut vite = Vite::start(v4(), Answer::Accept(None)).await;
    let (head, _stream) = request(daemon(vite.port).await, "/__vite_hmr", &UPGRADE[..3]).await;
    assert_eq!(head.second(), "400", "{head:?}");
    assert!(
        vite.dials.try_recv().is_err(),
        "a refused client reached Vite"
    );
}

/// uvicorn's `ServerProtocol` reads every `Sec-WebSocket-Protocol` header as a list of one or
/// more tokens before the route runs, and answers 400 to anything else
/// (`websockets/server.py:393-415`, `websockets/headers.py:103-115`, `:165-228`).
#[tokio::test]
async fn malformed_subprotocol_offer_400_without_a_dial() {
    let cases: [&[&str]; 10] = [
        &["a b"],
        &["a\tb"],
        &["a;b"],
        &["a/b"],
        &["\"a\""],
        &["caf\u{e9}"],
        &["\u{a0}vite-hmr"],
        &["vite-hmr", "b@d"],
        &[""],
        &[","],
    ];
    let mut vite = Vite::start(v4(), Answer::Accept(None)).await;
    let mut answers = Vec::new();
    for offer in cases {
        let headers: Vec<_> = offer
            .iter()
            .map(|value| ("Sec-WebSocket-Protocol", *value))
            .collect();
        let (head, _stream) = handshake(vite.port, "/__vite_hmr", &headers).await;
        answers.push((offer, head.second().to_owned()));
    }
    assert_eq!(answers, cases.map(|offer| (offer, "400".to_owned())));
    assert!(
        vite.dials.try_recv().is_err(),
        "a refused client reached Vite"
    );
}

/// The daemon's own `/ws` answers 426 to a version it does not speak, and so does the proxy.
/// Python answers 400 (`websockets/server.py:262-269`). Neither asks Vite.
#[tokio::test]
async fn client_version_other_than_13_426_without_a_dial() {
    let mut vite = Vite::start(v4(), Answer::Accept(None)).await;
    let address = daemon(vite.port).await;
    for version in [None, Some("8"), Some("14")] {
        let mut headers = vec![UPGRADE[0], UPGRADE[1], UPGRADE[3]];
        headers.extend(version.map(|version| ("Sec-WebSocket-Version", version)));
        let (head, _stream) = request(address, "/__vite_hmr", &headers).await;
        assert_eq!(
            (head.second(), head.get("sec-websocket-version")),
            ("426", Some("13")),
            "version {version:?}: {head:?}"
        );
    }
    assert!(
        vite.dials.try_recv().is_err(),
        "a refused client reached Vite"
    );
}

/// `_requested_websocket_subprotocols` (`_app_ui.py:203-210`) splits every header on commas
/// and drops the blanks. The client gets the one Vite chose, or none (`:114`).
#[tokio::test]
async fn subprotocol_split_offered_echoed() {
    let cases: [(&[&str], Option<&'static str>, &[&str]); 6] = [
        (&["vite-hmr"], Some("vite-hmr"), &["vite-hmr"]),
        (
            &[" vite-hmr ,, extra ", "third"],
            Some("extra"),
            &["vite-hmr", "extra", "third"],
        ),
        (
            &[",vite-hmr,,other,"],
            Some("other"),
            &["vite-hmr", "other"],
        ),
        (
            &["!#$%&'*+-.^_`|~09AZaz"],
            Some("!#$%&'*+-.^_`|~09AZaz"),
            &["!#$%&'*+-.^_`|~09AZaz"],
        ),
        (&["vite-hmr"], None, &["vite-hmr"]),
        (&[], None, &[]),
    ];
    for (requested, chosen, offered) in cases {
        let mut vite = Vite::start(v4(), Answer::Accept(chosen)).await;
        let headers: Vec<_> = requested
            .iter()
            .map(|value| ("Sec-WebSocket-Protocol", *value))
            .collect();
        let (response, _stream) = handshake(vite.port, "/__vite_hmr", &headers).await;
        assert_eq!(
            (response.second(), response.protocols()),
            ("101", Vec::from_iter(chosen)),
            "{requested:?}, Vite chose {chosen:?}"
        );
        assert_eq!(
            vite.dialled().await.request.protocols(),
            offered,
            "{requested:?}"
        );
    }
}

/// websockets fails the handshake when the server names a subprotocol it was not offered.
#[tokio::test]
async fn unoffered_subprotocol_403() {
    let cases: [&[(&str, &str)]; 2] = [&[("Sec-WebSocket-Protocol", "vite-hmr")], &[]];
    for headers in cases {
        let vite = Vite::start(v4(), Answer::Accept(Some("other"))).await;
        let (head, _stream) = handshake(vite.port, "/__vite_hmr", headers).await;
        assert_eq!(refusal(&head), FORBIDDEN, "offered {headers:?}: {head:?}");
    }
}

/// `ClientProtocol.process_response` (`websockets/client.py:147-170`, `:248-283`) wants an
/// `upgrade` option, one protocol over all the `Upgrade` headers, one proof of the key and at
/// most one subprotocol. Each expected answer is what it made of the same headers.
#[tokio::test]
async fn vite_handshake_answer_checked_like_websockets() {
    const PROOF: &str = "Sec-WebSocket-Accept: {accept}";
    let cases: [(&[&str], &str); 13] = [
        (&["Upgrade: WebSocket", "Connection: Upgrade", PROOF], "101"),
        (
            &[
                "Upgrade: ,websocket,",
                "Connection: keep-alive",
                "Connection: UPGRADE",
                PROOF,
                "Sec-WebSocket-Protocol: ,vite-hmr,",
            ],
            "101 vite-hmr",
        ),
        (&["Connection: Upgrade", PROOF], "403"),
        (&["Upgrade: h2c", "Connection: Upgrade", PROOF], "403"),
        (
            &["Upgrade: websocket/13", "Connection: Upgrade", PROOF],
            "403",
        ),
        (
            &["Upgrade: websocket, h2c", "Connection: Upgrade", PROOF],
            "403",
        ),
        (
            &[
                "Upgrade: websocket, websocket",
                "Connection: Upgrade",
                PROOF,
            ],
            "403",
        ),
        (
            &[
                "Upgrade: websocket",
                "Upgrade: h2c",
                "Connection: Upgrade",
                PROOF,
            ],
            "403",
        ),
        (
            &[
                "Upgrade: websocket",
                "Upgrade: websocket",
                "Connection: Upgrade",
                PROOF,
            ],
            "403",
        ),
        (&["Upgrade: websocket", PROOF], "403"),
        (
            &["Upgrade: websocket", "Connection: Upgrade, a b", PROOF],
            "403",
        ),
        (&["Upgrade: websocket", "Connection: Upgrade"], "403"),
        (
            &["Upgrade: websocket", "Connection: Upgrade", PROOF, PROOF],
            "403",
        ),
    ];
    let offer = [("Sec-WebSocket-Protocol", "vite-hmr")];
    let mut answers = Vec::new();
    for (lines, _) in cases {
        let answer = format!(
            "HTTP/1.1 101 Switching Protocols\r\n{}\r\n\r\n",
            lines.join("\r\n")
        );
        let vite = Vite::start(v4(), Answer::Write(answer)).await;
        let (head, _stream) = handshake(vite.port, "/__vite_hmr", &offer).await;
        let status_and_protocols = [vec![head.second()], head.protocols()].concat();
        answers.push((lines, status_and_protocols.join(" ")));
    }
    assert_eq!(
        answers,
        cases.map(|(lines, expected)| (lines, expected.to_owned()))
    );
}

/// `_app_ui.py:116-151`. A ping is answered by the side that gets it and goes no further.
#[tokio::test]
async fn text_and_binary_both_ways() {
    let (mut client, dial) = relay().await;
    let mut vite = dial.socket().await;
    let data = [
        Message::text("{\"type\":\"update\"}"),
        Message::binary(vec![0, 0xff, 0x80]),
    ];

    send(&mut client, [Message::Ping("from the client".into())]).await;
    send(&mut client, data.clone()).await;
    assert_eq!(receive(&mut vite, 2).await, data, "client to Vite");
    assert_eq!(
        receive(&mut client, 1).await,
        [Message::Pong("from the client".into())]
    );

    send(&mut vite, [Message::Ping("from Vite".into())]).await;
    send(&mut vite, data.clone()).await;
    assert_eq!(receive(&mut client, 2).await, data, "Vite to client");
    assert_eq!(
        receive(&mut vite, 1).await,
        [Message::Pong("from Vite".into())]
    );
}

fn empty_then_marker() -> [Message; 3] {
    [
        Message::text(""),
        Message::binary(Vec::new()),
        Message::text("end"),
    ]
}

/// Python's checks are `is not None` (`_app_ui.py:123-128`), so an empty message passes.
#[tokio::test]
async fn empty_text_client_to_vite_relayed() {
    let (mut client, dial) = relay().await;
    send(&mut client, empty_then_marker()).await;
    let mut vite = dial.socket().await;
    assert_eq!(receive(&mut vite, 3).await, empty_then_marker());
}

/// The route relays an empty message this way too (`_app_ui.py:138-142`). uvicorn 0.40.0
/// then drops it (`websockets_sansio_impl.py:366-369` tests truth, not `None`). The native
/// proxy keeps it: every frame Vite sends reaches the client.
#[tokio::test]
async fn empty_binary_vite_to_client_relayed() {
    let (mut client, dial) = relay().await;
    let mut vite = dial.socket().await;
    send(&mut vite, empty_then_marker()).await;
    assert_eq!(receive(&mut client, 3).await, empty_then_marker());
}

/// The same for an empty text message alone, which Python's browser never sees either.
#[tokio::test]
async fn empty_text_vite_to_client_relayed() {
    let (mut client, dial) = relay().await;
    let mut vite = dial.socket().await;
    let sent = [Message::text(""), Message::text("end")];
    send(&mut vite, sent.clone()).await;
    assert_eq!(receive(&mut client, 2).await, sent);
}

/// `websockets.connect` gets the target and the subprotocols alone (`_app_ui.py:107-111`).
/// Nothing else the browser sent, its credentials first, may reach Vite.
#[tokio::test]
async fn no_cookie_or_authorization_upstream() {
    let mut vite = Vite::start(v4(), Answer::Accept(Some("vite-hmr"))).await;
    let sent = [
        (
            "Cookie",
            "gobby_session=secret; gobby_browser_testing=secret",
        ),
        ("Authorization", "Bearer secret"),
        ("Proxy-Authorization", "Basic secret"),
        ("Origin", "https://daemon.test"),
        ("Referer", "https://daemon.test/?secret"),
        ("User-Agent", "secret"),
        ("X-Forwarded-For", "192.0.2.7"),
        ("X-Gobby-Anything", "secret"),
        ("Sec-WebSocket-Protocol", "vite-hmr"),
    ];
    let (response, _stream) = handshake(vite.port, "/__vite_hmr", &sent).await;
    assert_eq!(response.second(), "101", "{response:?}");

    let upstream = vite.dialled().await.request;
    let names: BTreeSet<_> = upstream.headers.iter().map(|(name, _)| &**name).collect();
    assert_eq!(
        names,
        BTreeSet::from([
            "connection",
            "host",
            "sec-websocket-key",
            "sec-websocket-protocol",
            "sec-websocket-version",
            "upgrade",
        ])
    );
    let host = format!("localhost:{}", vite.port);
    assert_eq!(upstream.get("host"), Some(host.as_str()));
    assert_ne!(
        upstream.get("sec-websocket-key"),
        Some(UPGRADE[3].1),
        "the upstream handshake has its own key"
    );
}

/// When Vite's side ends, the client is closed with 1000 and no reason, whatever Vite said
/// (`_app_ui.py:147-151`).
#[tokio::test]
async fn client_closed_1000() {
    let (client, dial) = relay().await;
    let mut vite = dial.socket().await;
    send(&mut vite, [closed(1012, "restart")]).await;
    let (seen, _) = tokio::join!(drain(client), drain(vite));
    assert_eq!(seen, [closed(1000, "")], "Vite closed with 1012");

    let (client, dial) = relay().await;
    drop(dial);
    assert_eq!(drain(client).await, [closed(1000, "")], "Vite vanished");
}

/// The first side to finish cancels the other (`_app_ui.py:153-163`): when the client goes,
/// Vite is closed with 1000 (`:133-134`) and both connections end.
#[tokio::test]
async fn first_side_done_cancels_other() {
    let (mut client, dial) = relay().await;
    let vite = dial.socket().await;
    send(&mut client, [closed(4001, "bye")]).await;
    let (echoed, seen) = tokio::join!(drain(client), drain(vite));
    assert_eq!(seen, [closed(1000, "")], "the client closed with 4001");
    assert_eq!(echoed, [closed(4001, "bye")], "its own close comes back");

    let (client, dial) = relay().await;
    let vite = dial.socket().await;
    drop(client);
    assert_eq!(drain(vite).await, [closed(1000, "")], "the client vanished");
}

/// The target is `str(websocket.query_params)` behind the decoded path, parsed again by
/// websockets (`_app_ui.py:192-198`; `websockets/uri.py:60-108`). Each expected value was
/// read off the wire behind the Python proxy.
#[tokio::test]
async fn query_reencoded_like_starlette() {
    let cases = [
        ("/__vite_hmr", "/__vite_hmr"),
        ("/__vite_hmr?", "/__vite_hmr"),
        ("/__vite_hmr?&", "/__vite_hmr"),
        ("/__vite_hmr?token=webui", "/__vite_hmr?token=webui"),
        ("/__vite_hmr?a", "/__vite_hmr?a="),
        ("/__vite_hmr?a=&b=1&&a=2", "/__vite_hmr?a=&b=1&a=2"),
        (
            "/__vite_hmr?q=a+b%20c&t=%7E~*!'()/?:@;,$",
            "/__vite_hmr?q=a+b+c&t=~~%2A%21%27%28%29%2F%3F%3A%40%3B%2C%24",
        ),
        (
            "/__vite_hmr?a=1;b=2&%61=%3D%26",
            "/__vite_hmr?a=1%3Bb%3D2&a=%3D%26",
        ),
        (
            "/__vite_hmr?u=%C3%A9&bad=%FF&p=%25&h=%23",
            "/__vite_hmr?u=%C3%A9&bad=%EF%BF%BD&p=%25&h=%23",
        ),
        ("/__vite_hmr?x=%zz&y=%4", "/__vite_hmr?x=%25zz&y=%254"),
    ];
    let expected = cases.map(|(requested, upstream)| (requested, upstream.to_owned()));
    assert_eq!(upstream_targets(&cases).await, expected);
}

/// The route takes the decoded path (`_app_ui.py:190-195`), and websockets quotes it again
/// only when the whole address is not ASCII, the query with it (`websockets/uri.py:94-101`).
#[tokio::test]
async fn path_decoded_like_starlette() {
    let cases = [
        ("/__vite_hmr/", "/__vite_hmr"),
        ("/__vite_hmr//x", "/__vite_hmr//x"),
        ("/__vite_hmr/client?x=1", "/__vite_hmr/client?x=1"),
        ("/__vite_hmr/a/b%2Fc/%C3%A9", "/__vite_hmr/a/b/c/%C3%A9"),
        ("/__vite_hmr/a%25b", "/__vite_hmr/a%b"),
        ("/__vite_hmr/a%3Fb=%31?c=2", "/__vite_hmr/a?b=1?c=2"),
        ("/__vite_hmr/a%20b%C3%A9", "/__vite_hmr/a%20b%C3%A9"),
        (
            "/__vite_hmr/%C3%A9?c=%C3%A9+d%25",
            "/__vite_hmr/%C3%A9?c=%25C3%25A9+d%2525",
        ),
    ];
    let expected = cases.map(|(requested, upstream)| (requested, upstream.to_owned()));
    assert_eq!(upstream_targets(&cases).await, expected);
}

/// A decoded `#` makes the address one websockets refuses (`websockets/uri.py:79-80`).
#[tokio::test]
async fn fragment_in_path_403_without_a_dial() {
    let mut vite = Vite::start(v4(), Answer::Accept(None)).await;
    let (head, _stream) = handshake(vite.port, "/__vite_hmr/a%23b", &[]).await;
    assert_eq!(refusal(&head), FORBIDDEN, "{head:?}");
    assert!(vite.dials.try_recv().is_err(), "the address was dialled");
}

/// Python sends Vite a target with any of these as it is. No HTTP request can carry one, so
/// the native proxy refuses it. Tab, CR and LF are dropped from the address before that.
#[tokio::test]
async fn unsendable_character_in_path_403_without_a_dial() {
    let mut vite = Vite::start(v4(), Answer::Accept(None)).await;
    let address = daemon(vite.port).await;
    let controls_and_space = (0..=b' ').filter(|byte| !b"\t\r\n".contains(byte));
    for byte in controls_and_space.chain(*b"<>`") {
        let target = format!("/__vite_hmr/a%{byte:02X}b");
        let (head, _stream) = request(address, &target, &UPGRADE).await;
        assert_eq!(refusal(&head), FORBIDDEN, "{target}: {head:?}");
    }
    assert!(vite.dials.try_recv().is_err(), "an address was dialled");
}

/// Each requested target with the one Vite saw for it, or with the answer that refused it.
async fn upstream_targets<'a>(cases: &[(&'a str, &str)]) -> Vec<(&'a str, String)> {
    let mut vite = Vite::start(v4(), Answer::Accept(None)).await;
    let address = daemon(vite.port).await;
    let mut seen = Vec::new();
    for (requested, _) in cases {
        let (head, _stream) = request(address, requested, &UPGRADE).await;
        let upstream = match head.second() {
            "101" => vite.dialled().await.request.second().to_owned(),
            _ => head.line,
        };
        seen.push((*requested, upstream));
    }
    seen
}

/// The address is `ws://localhost:<port>` (`_app_ui.py:193`), and Vite may listen on either
/// loopback address alone.
#[tokio::test]
async fn vite_reached_on_either_loopback_address() {
    for ip in available_loopbacks() {
        let vite = Vite::start(ip, Answer::Accept(None)).await;
        let (head, _stream) = handshake(vite.port, "/__vite_hmr", &[]).await;
        assert_eq!(head.second(), "101", "Vite on {ip}: {head:?}");
    }
}

/// `websockets.connect` takes at most 1 MiB in one message from Vite, counted over its
/// frames. A longer one ends the relay as any lost backend does.
#[tokio::test]
async fn max_message_1mib() {
    let half = VITE_MESSAGE_LIMIT / 2;
    let whole = Message::binary(vec![b'x'; VITE_MESSAGE_LIMIT + 1]);
    let cases = [
        ("one frame", vec![whole]),
        ("two frames", two_frames(half, half + 1).to_vec()),
    ];
    for (shape, too_long) in cases {
        let (mut client, dial) = relay().await;
        let mut vite = dial.socket().await;
        let longest = Message::binary(vec![b'x'; VITE_MESSAGE_LIMIT]);
        let (_, received) =
            tokio::join!(send(&mut vite, [longest.clone()]), receive(&mut client, 1));
        assert!(received == [longest], "{shape}: 1 MiB was not relayed");

        let sending = async {
            for frame in too_long {
                // The proxy may hang up before the last byte is written.
                if vite.send(frame).await.is_err() {
                    break;
                }
            }
        };
        let (_, seen) = tokio::join!(within("the long message", sending), drain(client));
        let sizes: Vec<_> = seen.iter().map(Message::len).collect();
        assert!(
            seen == [closed(1000, "")],
            "{shape}: the client got messages of {sizes:?} bytes"
        );
    }
}

/// The limit on the client's side is uvicorn's, 16 MiB. A longer message reads as a lost
/// client, so Vite is closed with 1000 and gets none of it.
#[tokio::test]
async fn client_message_16mib() {
    let (mut client, dial) = relay().await;
    let mut vite = dial.socket().await;
    let longest = Message::binary(vec![b'x'; CLIENT_MESSAGE_LIMIT]);
    let (_, received) = tokio::join!(send(&mut client, [longest.clone()]), receive(&mut vite, 1));
    assert!(received == [longest], "16 MiB was not relayed");

    let half = CLIENT_MESSAGE_LIMIT / 2;
    let sending = async {
        for frame in two_frames(half, half + 1) {
            // The proxy may hang up before the last byte is written.
            if client.send(frame).await.is_err() {
                break;
            }
        }
    };
    let (_, seen) = tokio::join!(within("the long message", sending), drain(vite));
    let sizes: Vec<_> = seen.iter().map(Message::len).collect();
    assert!(
        seen == [closed(1000, "")],
        "Vite got messages of {sizes:?} bytes"
    );
}

/// Moves the clock on by `seconds` and lets it run again. A clock left paused would jump
/// to the next timer whenever the sockets are a moment late.
pub(super) async fn skip(seconds: u64) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(seconds)).await;
    tokio::time::resume();
}

/// A wait that began after `before` ended in `range` seconds, or a few late on a busy host.
pub(super) fn assert_waited(before: Instant, range: std::ops::RangeInclusive<u64>) {
    let waited = before.elapsed();
    assert!(
        waited >= Duration::from_secs(*range.start())
            && waited <= Duration::from_secs(*range.end() + 5),
        "{range:?} s expected, {waited:?} passed"
    );
}

/// `open_timeout` of `websockets.connect` is 10 s. Vite has the request and is silent.
#[tokio::test]
async fn open_timeout_10s() {
    let mut vite = Vite::start(v4(), Answer::Silent).await;
    let address = daemon(vite.port).await;
    let before = Instant::now();
    let nine_seconds_in = async {
        let dial = vite.dialled().await;
        skip(9).await;
        // Held open: the proxy must not see Vite hang up.
        let _open = dial;
        std::future::pending::<()>().await;
    };
    let (head, _stream) = tokio::select! {
        answer = request(address, "/__vite_hmr", &UPGRADE) => answer,
        () = nine_seconds_in => unreachable!("it never ends"),
    };
    assert_eq!(refusal(&head), FORBIDDEN, "{head:?}");
    assert_waited(before, 10..=10);
}

/// The first byte of an unfragmented frame of each kind.
const TEXT: u8 = 0x81;
const BINARY: u8 = 0x82;
const PING: u8 = 0x89;
const PONG: u8 = 0x8a;

/// Reads one frame of the proxy off the wire, where no library answers a ping, and gives its
/// payload. It must be of this kind and short.
async fn read_frame(stream: &mut TcpStream, kind: u8) -> Vec<u8> {
    within("a frame to Vite", async {
        let mut head = [0; 2];
        stream.read_exact(&mut head).await.expect("a frame's head");
        assert_eq!(head[0], kind, "the kind of the frame to Vite");
        let mut mask = [0; 4];
        stream.read_exact(&mut mask).await.expect("a frame's mask");
        let mut payload = vec![0; usize::from(head[1] & 0x7f)];
        stream.read_exact(&mut payload).await.expect("a payload");
        for (byte, key) in payload.iter_mut().zip(mask.iter().cycle()) {
            *byte ^= key;
        }
        payload
    })
    .await
}

/// Sends the proxy pongs with these payloads, and returns once it has taken them all.
async fn send_pongs(dial: &mut Dial, client: &mut Socket, payloads: &[&[u8]]) {
    let pongs = payloads.iter().map(|payload| (PONG, *payload));
    let mut bytes = Vec::new();
    for (kind, payload) in pongs.chain([(TEXT, b"taken".as_slice())]) {
        bytes.extend([kind, u8::try_from(payload.len()).expect("a short payload")]);
        bytes.extend(payload);
    }
    dial.stream.write_all(&bytes).await.expect("send the pongs");
    assert_eq!(receive(client, 1).await, [Message::text("taken")]);
}

/// A relay 20 s old: when it was asked for, both ends, and the payload of its first ping.
async fn pinged_relay() -> (Instant, Socket, Dial, Vec<u8>) {
    let before = Instant::now();
    let (mut client, mut dial) = relay().await;
    // Once the relay runs, its first ping is due.
    send(&mut client, [Message::binary(Vec::new())]).await;
    read_frame(&mut dial.stream, BINARY).await;

    skip(19).await;
    let payload = read_frame(&mut dial.stream, PING).await;
    assert_waited(before, 20..=20);
    (before, client, dial, payload)
}

/// websockets pings Vite every 20 s and gives up when no pong comes within 20 s more. The
/// client's close may wait 10 s longer, for Vite to hang up.
#[tokio::test]
async fn vite_silent_to_pings_ends_the_relay() {
    let (before, mut client, dial, _) = pinged_relay().await;
    skip(19).await;
    assert_eq!(receive(&mut client, 1).await, [closed(1000, "")]);
    assert_waited(before, 40..=50);
    assert_eq!(
        drain(dial.socket().await).await,
        [closed(1011, "keepalive ping timeout")],
        "Vite is told why"
    );
}

/// `acknowledge_pings` ignores a pong that carries no outstanding ping's payload
/// (`websockets/asyncio/connection.py:764-766`), so such pongs are no sign of life.
#[tokio::test]
async fn unsolicited_pongs_do_not_keep_the_relay_open() {
    let (before, mut client, mut dial, _) = pinged_relay().await;
    send_pongs(&mut dial, &mut client, &[b"", b"unsolicited"]).await;
    skip(19).await;
    let mut vite = dial.socket().await;
    assert_eq!(
        receive(&mut vite, 1).await,
        [closed(1011, "keepalive ping timeout")]
    );
    assert_eq!(receive(&mut client, 1).await, [closed(1000, "")]);
    assert_waited(before, 40..=50);
}

/// The pong that carries a ping's payload answers it, and that ping only: each has a payload
/// of its own (`websockets/asyncio/connection.py:706-715`).
#[tokio::test]
async fn answered_pings_keep_the_relay_open() {
    let (before, mut client, mut dial, first) = pinged_relay().await;
    send_pongs(&mut dial, &mut client, &[&first]).await;
    skip(19).await;
    let second = read_frame(&mut dial.stream, PING).await;
    assert_waited(before, 40..=40);
    assert_ne!(first, second, "two pings with one payload");

    send_pongs(&mut dial, &mut client, &[&second]).await;
    skip(19).await;
    read_frame(&mut dial.stream, PING).await;
    assert_waited(before, 60..=60);

    send_pongs(&mut dial, &mut client, &[&second]).await;
    skip(19).await;
    let mut vite = dial.socket().await;
    assert_eq!(
        receive(&mut vite, 1).await,
        [closed(1011, "keepalive ping timeout")],
        "the pong of an earlier ping was taken for the last one's"
    );
}

/// `backend.close()` waits 10 s for Vite's answer (`close_timeout`), then drops the
/// connection, so a stuck dev server keeps nothing of a client that left.
#[tokio::test]
async fn vite_ignoring_the_close_is_dropped_after_10s() {
    let (mut client, mut dial) = relay().await;
    let before = Instant::now();
    send(&mut client, [closed(1000, "")]).await;
    assert_eq!(receive(&mut client, 1).await, [closed(1000, "")]);
    let close = within("the close", dial.stream.read_u8()).await;
    assert_eq!(close.expect("read the close"), 0x88, "a whole close");

    skip(9).await;
    let mut rest = Vec::new();
    within(
        "the end of the connection",
        dial.stream.read_to_end(&mut rest),
    )
    .await
    .expect("an orderly end");
    assert_waited(before, 10..=10);
}

/// Python's client follows a redirect of the handshake. The native proxy follows none, so
/// Vite cannot send it to another address.
#[tokio::test]
async fn handshake_redirect_not_followed() {
    let mut elsewhere = Vite::start(v4(), Answer::Accept(None)).await;
    let redirect = format!(
        "HTTP/1.1 302 Found\r\nLocation: ws://localhost:{}/__vite_hmr\r\n\
         Content-Length: 0\r\n\r\n",
        elsewhere.port
    );
    let mut vite = Vite::start(v4(), Answer::Write(redirect)).await;
    let (head, _stream) = handshake(vite.port, "/__vite_hmr", &[]).await;
    assert_eq!(refusal(&head), FORBIDDEN, "{head:?}");
    assert_eq!(vite.dialled().await.request.second(), "/__vite_hmr");
    assert!(
        vite.dials.try_recv().is_err() && elsewhere.dials.try_recv().is_err(),
        "the redirect was followed"
    );
}

/// The WebSocket library has no permessage-deflate, so neither handshake may name it, even
/// for a browser that offers it.
#[tokio::test]
async fn no_permessage_deflate_offered() {
    let mut vite = Vite::start(v4(), Answer::Accept(None)).await;
    let offer = [(
        "Sec-WebSocket-Extensions",
        "permessage-deflate; client_max_window_bits",
    )];
    let (head, _stream) = handshake(vite.port, "/__vite_hmr", &offer).await;
    let upstream = vite.dials.try_recv().ok().map(|dial| dial.request);
    let extensions = |head: &Head| head.get("sec-websocket-extensions").map(str::to_owned);
    assert_eq!(
        (
            head.second(),
            extensions(&head),
            upstream.as_ref().map(extensions)
        ),
        ("101", None, Some(None)),
        "{head:?}"
    );
}
