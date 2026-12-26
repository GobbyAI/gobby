//! Telegram calls. `fixtures/telegram_http.json` holds series of answers with what Python's
//! `TelegramAdapter._post_json` did with them; the other tests talk to a loopback server.
//! Nothing here reaches Telegram.

use std::cell::{Cell, RefCell};
use std::error::Error;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use gobby_comms::telegram_http::{
    REQUEST_TIMEOUT, TelegramHttp, TelegramHttpError, read_reply, with_retries,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;

const TOKEN: &str = "123:fake-token";

fn transport_error(kind: &str) -> TelegramHttpError {
    match kind {
        "unsent" => TelegramHttpError::Unsent,
        "read_failed" => TelegramHttpError::ReadFailed,
        "timed_out" => TelegramHttpError::TimedOut,
        "failed" => TelegramHttpError::Failed,
        other => panic!("unknown error {other}"),
    }
}

/// The error in the fixture's terms.
fn described(error: &TelegramHttpError) -> Value {
    match error {
        TelegramHttpError::Status {
            status,
            description,
            retry_after,
            ..
        } => json!({
            "kind": "status",
            "status": status,
            "description": description,
            "retry_after": retry_after.map(|wait| wait.as_secs_f64()),
        }),
        TelegramHttpError::Unsent => json!({"kind": "unsent"}),
        TelegramHttpError::ReadFailed => json!({"kind": "read_failed"}),
        TelegramHttpError::TimedOut => json!({"kind": "timed_out"}),
        TelegramHttpError::Failed => json!({"kind": "failed"}),
        TelegramHttpError::NotJson(_) => json!({"kind": "not_json"}),
        TelegramHttpError::NotAnObject(_) => {
            json!({"kind": "not_an_object", "text": error.to_string()})
        }
        other => panic!("unexpected error {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn answers_are_retried_as_in_python() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/telegram_http.json")).expect("fixture");
    assert_eq!(fixture["token"], TOKEN);
    let cases = fixture["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), 44);
    for case in cases {
        let mut expected = case.clone();
        // Native channel holds are capped. The Python capture still defines every
        // other observable result, including retry decisions and reported waits.
        for wait in expected["backoffs"].as_array_mut().expect("backoffs") {
            *wait = json!(wait.as_f64().expect("wait").min(120.0));
        }
        let replies = case["replies"].as_array().expect("replies");
        let next = Cell::new(0);
        let begun = RefCell::new(Vec::new());
        let backoffs = Mutex::new(Vec::new());
        let message_id = (case["redeliver"] == true).then_some("message");
        let result = with_retries(
            message_id,
            &|wait| backoffs.lock().expect("backoffs").push(wait.as_secs_f64()),
            || {
                begun.borrow_mut().push(Instant::now());
                let reply = &replies[next.replace(next.get() + 1)];
                async move {
                    if let Some(kind) = reply["error"].as_str() {
                        return Err(transport_error(kind));
                    }
                    let status = reply["status"]
                        .as_u64()
                        .and_then(|it| u16::try_from(it).ok());
                    read_reply(
                        "sendMessage",
                        TOKEN,
                        status.expect("status"),
                        reply["retry_after"].as_str(),
                        reply["body"].as_str().expect("body").as_bytes(),
                    )
                }
            },
        )
        .await;

        let begun = begun.into_inner();
        let sleeps: Vec<f64> = begun
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).as_secs_f64())
            .collect();
        let mut answer = match &result {
            Ok(body) => json!({"body": body}),
            Err(error) => described(error),
        };
        for (key, value) in [
            ("name", case["name"].clone()),
            ("redeliver", case["redeliver"].clone()),
            ("replies", json!(replies[..next.get()])),
            ("sleeps", json!(sleeps)),
            ("backoffs", json!(*backoffs.lock().expect("backoffs"))),
        ] {
            answer[key] = value;
        }
        assert_eq!(answer, expected);
    }
}

#[tokio::test(start_paused = true)]
async fn telegram_huge_json_retry_after_caps_the_hold_without_retrying() {
    let attempts = Cell::new(0);
    let waits = Mutex::new(Vec::new());
    let started = Instant::now();
    let error = with_retries(
        None,
        &|wait| waits.lock().expect("waits").push(wait),
        || {
            attempts.set(attempts.get() + 1);
            assert_eq!(
                attempts.get(),
                1,
                "an oversized wait must end the retry loop"
            );
            std::future::ready(read_reply(
                "sendMessage",
                TOKEN,
                429,
                None,
                br#"{"parameters":{"retry_after":18446744073709551615}}"#,
            ))
        },
    )
    .await
    .expect_err("a rate-limited reply");
    let TelegramHttpError::Status { retry_after, .. } = error else {
        panic!("expected a status error, got {error:?}");
    };
    assert_eq!(retry_after, Some(Duration::from_secs(u64::MAX)));
    assert_eq!(attempts.get(), 1);
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(
        *waits.lock().expect("waits"),
        [Duration::from_secs(120)],
        "the channel hold must be capped at 120 seconds"
    );
}

#[tokio::test(start_paused = true)]
async fn telegram_invalid_json_retry_after_uses_the_header_or_retry_backoff() {
    for body in [
        br#"{"parameters":{"retry_after":-1}}"#.as_slice(),
        br#"{"parameters":{"retry_after":"unreadable"}}"#.as_slice(),
    ] {
        for (header, expected) in [(Some("7"), 7), (None, 1)] {
            let attempts = Cell::new(0);
            let waits = Mutex::new(Vec::new());
            let started = Instant::now();
            with_retries(
                None,
                &|wait| waits.lock().expect("waits").push(wait),
                || {
                    let result = if attempts.get() == 0 {
                        read_reply("sendMessage", TOKEN, 429, header, body)
                    } else {
                        read_reply("sendMessage", TOKEN, 200, None, b"{}")
                    };
                    attempts.set(attempts.get() + 1);
                    std::future::ready(result)
                },
            )
            .await
            .expect("the retry succeeds");
            let expected = Duration::from_secs(expected);
            assert_eq!(attempts.get(), 2);
            assert_eq!(*waits.lock().expect("waits"), [expected]);
            assert_eq!(started.elapsed(), expected);
        }
    }
}

/// What the loopback server does with one connection.
enum Answer {
    /// Reads the request, sends these bytes and closes.
    Send(&'static str),
    /// Closes with the request unread, which resets the connection.
    Reset,
    /// Reads the request and holds the connection until the client gives up.
    Hold,
    /// Reads the request and answers without end until the client hangs up.
    Endless,
}

/// Serves one connection per answer and returns the requests it read.
fn serve(answers: Vec<Answer>) -> (String, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let root = format!("http://{}", listener.local_addr().expect("address"));
    let server = thread::spawn(move || {
        let mut requests = Vec::new();
        for answer in answers {
            let (mut stream, _) = listener.accept().expect("accept");
            match answer {
                Answer::Send(text) => {
                    requests.push(read_request(&mut stream));
                    stream.write_all(text.as_bytes()).expect("answer");
                    stream.shutdown(Shutdown::Write).expect("close");
                }
                Answer::Reset => {
                    stream.peek(&mut [0]).expect("request");
                }
                Answer::Hold => {
                    requests.push(read_request(&mut stream));
                    // Ends with the client's close, in whichever way it closes.
                    let _ = stream.read(&mut [0]);
                }
                Answer::Endless => {
                    requests.push(read_request(&mut stream));
                    let mut part = "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n".to_owned();
                    while stream.write_all(part.as_bytes()).is_ok() {
                        part = " ".repeat(64 * 1024);
                    }
                }
            }
        }
        requests
    });
    (root, server)
}

/// The request's head and body; the body must be as long as the head says.
fn read_request(stream: &mut TcpStream) -> String {
    let mut request = Vec::new();
    let mut part = [0; 1024];
    loop {
        let text = String::from_utf8_lossy(&request).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length: ")?
                        .parse()
                        .ok()
                })
                .unwrap_or(0);
            if body.len() >= length {
                return text;
            }
        }
        let read = stream.read(&mut part).expect("read request");
        assert!(read > 0, "the request ended early: {text}");
        request.extend_from_slice(&part[..read]);
    }
}

fn client(root: &str) -> TelegramHttp {
    TelegramHttp::new(root, TOKEN, None).expect("client")
}

/// Everything an error can show, its causes included.
fn shown(error: &TelegramHttpError) -> String {
    let mut text = format!("{error} {error:?}");
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(&format!(" {cause} {cause:?}"));
        source = cause.source();
    }
    text
}

const SENT: &str = "HTTP/1.1 200 OK\r\ncontent-length: 33\r\nconnection: close\r\n\r\n{\"ok\":true,\"result\":{\"id\":12345}}";
const LIMITED: &str = "HTTP/1.1 429 Too Many Requests\r\nretry-after: 0.05\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";

#[tokio::test]
async fn a_rate_limited_post_is_sent_again() {
    let (root, server) = serve(vec![Answer::Send(LIMITED), Answer::Send(SENT)]);
    let waits = Mutex::new(Vec::new());
    let answer = client(&root)
        .post_json("sendMessage", &json!({"text": "hi"}), None, &|wait| {
            waits.lock().expect("waits").push(wait);
        })
        .await
        .expect("answer");
    assert_eq!(
        Value::Object(answer),
        json!({"ok": true, "result": {"id": 12345}})
    );
    assert_eq!(*waits.lock().expect("waits"), [Duration::from_millis(50)]);
    let requests = server.join().expect("server");
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert!(request.starts_with("POST /bot123:fake-token/sendMessage HTTP/1.1\r\n"));
        assert!(request.ends_with("\r\n\r\n{\"text\":\"hi\"}"), "{request}");
    }
}

#[tokio::test]
async fn each_way_a_call_fails_is_told_apart() {
    let cases = [
        (Answer::Reset, TelegramHttpError::ReadFailed),
        (Answer::Send(""), TelegramHttpError::Failed),
        (
            Answer::Send("HTTP/1.1 200 OK\r\ncontent-length: 50\r\n\r\n{"),
            TelegramHttpError::Failed,
        ),
        (
            Answer::Send(
                "HTTP/1.1 302 Found\r\nlocation: /elsewhere\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            ),
            TelegramHttpError::Status {
                method: "getMe".to_owned(),
                status: 302,
                description: String::new(),
                retry_after: None,
            },
        ),
    ];
    for (answer, expected) in cases {
        let (root, server) = serve(vec![answer]);
        let error = client(&root)
            .call_once("getMe", None)
            .await
            .expect_err("a failure");
        assert_eq!(error, expected);
        assert!(!shown(&error).contains(TOKEN));
        server.join().expect("server");
    }

    let closed = TcpListener::bind("127.0.0.1:0").expect("bind");
    let root = format!("http://{}", closed.local_addr().expect("address"));
    drop(closed);
    let error = client(&root)
        .call_once("getMe", None)
        .await
        .expect_err("a closed port");
    assert_eq!(error, TelegramHttpError::Unsent);
    assert!(!shown(&error).contains(TOKEN));
}

// The connection closes on a runtime thread while this one waits for the server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_endless_answer_is_cut_off() {
    let (root, server) = serve(vec![Answer::Endless]);
    let client = client(&root);
    let error = client
        .call_once("getUpdates", None)
        .await
        .expect_err("too long an answer");
    assert_eq!(error, TelegramHttpError::Failed);
    drop(client);
    server.join().expect("server");
}

#[test]
fn a_description_is_one_short_line_without_the_token() {
    let refused = |description: &str| {
        let body = json!({"description": description}).to_string();
        read_reply("sendMessage", TOKEN, 400, None, body.as_bytes()).expect_err("a refusal")
    };
    let error = refused(&format!(
        "bad\r\n\u{1b}[2J{TOKEN}\u{85}end\u{2028}line\u{2029}para\u{202e}bidi\u{200b}gap"
    ));
    assert_eq!(
        error.to_string(),
        "Telegram sendMessage failed with HTTP 400: bad   [2J*** end line para bidi gap"
    );
    // The token lies across the cut.
    let error = refused(&format!("{}{TOKEN}{}", "é".repeat(495), "x".repeat(900)));
    let TelegramHttpError::Status { description, .. } = &error else {
        panic!("unexpected error {error:?}");
    };
    assert_eq!(*description, format!("{}***xx", "é".repeat(495)));
}

/// A server that never answers: the wait for the answer gets [`REQUEST_TIMEOUT`].
#[tokio::test(start_paused = true)]
async fn a_silent_answer_times_out_after_thirty_seconds() {
    let (root, server) = serve(vec![Answer::Hold]);
    let client = client(&root);
    let begun = Instant::now();
    let error = client
        .call_once("getMe", None)
        .await
        .expect_err("no answer");
    assert_eq!(error, TelegramHttpError::TimedOut);
    assert_eq!(begun.elapsed().as_secs(), REQUEST_TIMEOUT.as_secs());
    assert!(!shown(&error).contains(TOKEN));
    drop(server);
}

/// One step of a scripted answer.
enum Step {
    Wait(Duration),
    Write(&'static str),
}

/// Serves one connection on a task of the test's own runtime, its waits on the paused clock
/// that [`ticking`] moves. Reads the request, then plays `steps` until they end or the client
/// hangs up. Returns the root, the count of writes made so far, and what the server saw.
fn serve_steps(steps: Vec<Step>) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<Served>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let root = format!("http://{}", listener.local_addr().expect("address"));
    let written = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&written);
    let server = tokio::spawn(async move {
        let listener = tokio::net::TcpListener::from_std(listener).expect("listener");
        let (mut stream, _) = listener.accept().await.expect("accept");
        let request = read_request_async(&mut stream).await;
        let received = Instant::now();
        let mut last_write = None;
        for step in steps {
            match step {
                Step::Wait(gap) => tokio::time::sleep(gap).await,
                Step::Write(text) => {
                    if stream.write_all(text.as_bytes()).await.is_err() {
                        break;
                    }
                    last_write = Some(Instant::now());
                    count.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
        Served {
            request,
            answering: last_write.map(|at| at - received),
        }
    });
    (root, written, server)
}

/// What [`serve_steps`] saw, its times on the paused clock.
struct Served {
    request: String,
    /// From the whole request being in to the last write made.
    answering: Option<Duration>,
}

/// [`read_request`] on a tokio stream.
async fn read_request_async(stream: &mut tokio::net::TcpStream) -> String {
    let mut request = Vec::new();
    let mut part = [0; 1024];
    loop {
        let text = String::from_utf8_lossy(&request).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length: ")?
                        .parse()
                        .ok()
                })
                .unwrap_or(0);
            if body.len() >= length {
                return text;
            }
        }
        let read = stream.read(&mut part).await.expect("read request");
        assert!(read > 0, "the request ended early: {text}");
        request.extend_from_slice(&part[..read]);
    }
}

/// The parts of [`SENT`]'s 33-byte body.
const SENT_PARTS: [&str; 5] = ["{\"ok\":", "true,", "\"result\"", ":{\"id\"", ":12345}}"];
const SENT_HEAD: &str = "HTTP/1.1 200 OK\r\ncontent-length: 33\r\nconnection: close\r\n\r\n";

/// The head of [`SENT`] at once, then each part of its body after `gap`.
fn trickled(gap: Duration) -> Vec<Step> {
    let mut steps = vec![Step::Write(SENT_HEAD)];
    for part in SENT_PARTS {
        steps.push(Step::Wait(gap));
        steps.push(Step::Write(part));
    }
    steps
}

/// Well under [`REQUEST_TIMEOUT`].
const TRICKLE_GAP: Duration = Duration::from_secs(10);

/// How far [`ticking`] moves the paused clock at a time.
const TICK: Duration = Duration::from_secs(1);

/// The most ticks [`ticking`] gives a call before the test fails.
const MAX_TICKS: u32 = 600;

/// Runs `call` while the paused clock moves one [`TICK`] at a time, each tick only after the
/// sockets have had real time to carry what was written, so no timer fires before bytes sent
/// ahead of it arrive. Returns the call's result and the time it took on that clock.
async fn ticking<T: Send + 'static>(
    call: impl Future<Output = T> + Send + 'static,
) -> (T, Duration) {
    // An unfinished blocking task keeps the paused clock from jumping on its own.
    let (release, held) = std::sync::mpsc::channel::<()>();
    let holder = tokio::task::spawn_blocking(move || held.recv().ok());
    let begun = Instant::now();
    let task = tokio::spawn(call);
    let mut ticks = 0;
    loop {
        // Lets the runtime carry loopback bytes in real time while the clock stands still.
        tokio::task::spawn_blocking(|| thread::sleep(Duration::from_millis(5)))
            .await
            .expect("settle");
        if task.is_finished() {
            break;
        }
        ticks += 1;
        assert!(ticks <= MAX_TICKS, "the call never ended");
        tokio::time::advance(TICK).await;
    }
    let took = begun.elapsed();
    drop(release);
    holder.await.expect("holder");
    (task.await.expect("call"), took)
}

/// Python's limits are per phase: each read of the answer gets [`REQUEST_TIMEOUT`], and an
/// ordinary call has no total limit. An answer still arriving after 50 s, never silent for
/// 30 s, is read whole.
#[tokio::test(start_paused = true)]
async fn an_answer_that_keeps_arriving_has_no_total_limit() {
    let (root, written, server) = serve_steps(trickled(TRICKLE_GAP));
    let client = client(&root);
    let (answer, took) = ticking(async move {
        client
            .post_json("sendMessage", &json!({"text": "hi"}), None, &|_| {})
            .await
    })
    .await;
    let answer = answer.unwrap_or_else(|error| {
        panic!(
            "{error:?} after {took:?} with {} of 6 writes made",
            written.load(Ordering::SeqCst)
        )
    });
    assert_eq!(
        Value::Object(answer),
        json!({"ok": true, "result": {"id": 12345}})
    );
    // Timed by the server, so a late accept or read on real time cannot shift it.
    let served = server.await.expect("server");
    assert_eq!(served.answering, Some(5 * TRICKLE_GAP));
    assert!(took >= 5 * TRICKLE_GAP, "the call took only {took:?}");
    let request = served.request;
    assert!(request.starts_with("POST /bot123:fake-token/sendMessage HTTP/1.1\r\n"));
    assert!(request.ends_with("\r\n\r\n{\"text\":\"hi\"}"), "{request}");
}

/// The limit a long poll gives `call_within` bounds the whole call: an answer that keeps
/// arriving fails at that limit, not later.
#[tokio::test(start_paused = true)]
async fn a_long_poll_keeps_its_own_total_limit() {
    let limit = Duration::from_secs(35);
    let mut steps = trickled(TRICKLE_GAP);
    // Twice as slow as the limit allows in all.
    steps.extend(trickled(TRICKLE_GAP).into_iter().skip(1));
    let (root, written, server) = serve_steps(steps);
    let client = client(&root);
    let (error, took) =
        ticking(async move { client.call_within("getUpdates", None, limit).await }).await;
    let error = error.expect_err("the limit passes first");
    assert_eq!(error, TelegramHttpError::TimedOut);
    assert_eq!(took, limit);
    // The head and three parts arrived before the limit.
    assert_eq!(written.load(Ordering::SeqCst), 4);
    assert!(!shown(&error).contains(TOKEN));
    server.abort();
}

/// A long poll is silent until Telegram has an update or its own wait ends; its limit, not
/// [`REQUEST_TIMEOUT`], bounds that silence.
#[tokio::test(start_paused = true)]
async fn a_long_poll_may_be_silent_past_thirty_seconds() {
    let limit = Duration::from_secs(35);
    let silence = Duration::from_secs(32);
    let (root, written, server) = serve_steps(vec![Step::Wait(silence), Step::Write(SENT)]);
    let client = client(&root);
    let (answer, took) =
        ticking(async move { client.call_within("getUpdates", None, limit).await }).await;
    let answer = answer.unwrap_or_else(|error| {
        panic!(
            "{error:?} after {took:?} with {} writes made",
            written.load(Ordering::SeqCst)
        )
    });
    assert_eq!(
        Value::Object(answer),
        json!({"ok": true, "result": {"id": 12345}})
    );
    // Timed by the server, so a late accept or read on real time cannot shift it.
    let served = server.await.expect("server");
    assert_eq!(served.answering, Some(silence));
    assert!(took >= silence, "the call took only {took:?}");
}

#[tokio::test]
async fn a_socks_proxy_looks_up_the_host_itself() {
    for scheme in ["socks5", "socks5h"] {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        let proxy = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut methods = [0; 3];
            stream.read_exact(&mut methods).expect("methods");
            stream.write_all(&[5, 0]).expect("no authentication");
            let mut head = [0; 5];
            stream.read_exact(&mut head).expect("request");
            let mut host = vec![0; usize::from(head[4])];
            stream.read_exact(&mut host).expect("host");
            (head[3], String::from_utf8(host).expect("host text"))
        });
        let address = format!("{scheme}://127.0.0.1:{port}");
        let error = TelegramHttp::new("http://telegram.invalid", TOKEN, Some(&address))
            .expect("client")
            .call_once("getMe", None)
            .await
            .expect_err("the proxy hangs up");
        assert_eq!(error, TelegramHttpError::Unsent);
        // Address type 3 is a host name.
        assert_eq!(
            proxy.join().expect("proxy"),
            (3, "telegram.invalid".to_owned()),
            "{scheme}"
        );
    }
}
