//! Telegram calls. `fixtures/telegram_http.json` holds series of answers with what Python's
//! `TelegramAdapter._post_json` did with them; the other tests talk to a loopback server.
//! Nothing here reaches Telegram.

use std::cell::{Cell, RefCell};
use std::error::Error;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Mutex;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use gobby_comms::telegram_http::{
    REQUEST_TIMEOUT, TelegramHttp, TelegramHttpError, read_reply, with_retries,
};
use serde_json::{Value, json};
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
        assert_eq!(&answer, case);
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

#[tokio::test(start_paused = true)]
async fn a_whole_request_has_thirty_seconds() {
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
