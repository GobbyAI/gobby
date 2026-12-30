use std::net::Ipv4Addr;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use super::seat::send_restart;

const PAYLOAD: &str = "eyJraW5kIjoiYWdlbnQifQ";
const SIGNATURE: &str = "QkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkI";
const NONCE: &str = "fixture-nonce";
// Python's signed_request_mac over the empty body and the force/terminals flags below.
const MAC: &str = "33a01c2d17b6f96dd31737fe7c1ac0d85b35433ce47fb82e512f49d76e8bab24";

async fn read_fixture_request(stream: &mut TcpStream) -> (String, String) {
    let mut reader = BufReader::new(stream);
    let mut headers = String::new();
    loop {
        let mut line = String::new();
        let count = reader.read_line(&mut line).await.expect("read HTTP header");
        assert_ne!(count, 0, "request ended before the headers were complete");
        if line == "\r\n" {
            break;
        }
        headers.push_str(&line);
    }
    let length = headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, length)| length.trim().parse().expect("body length"));
    assert!(length < 1024, "fixture received an oversized request");
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.expect("read HTTP body");
    (headers, String::from_utf8(body).expect("UTF-8 HTTP body"))
}

async fn reply(stream: &mut TcpStream, status: &str, extra_headers: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
         Connection: close\r\nContent-Length: {}\r\n{extra_headers}\r\n{body}",
        body.len(),
    );
    stream.write_all(response.as_bytes()).await.expect("reply");
}

#[tokio::test]
async fn a_seat_sends_one_signed_request() {
    const CHILD: &str = "GOBBY_TEST_RESTART_PROXY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // A subprocess tests proxy settings without changing the environment of other rows.
        let proxy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("fixture proxy");
        let url = format!(
            "http://{}",
            proxy.local_addr().expect("fixture proxy address")
        );
        let mut command =
            tokio::process::Command::new(std::env::current_exe().expect("test binary"));
        command.args([
            "--exact",
            "command::restart::tests::a_seat_sends_one_signed_request",
        ]);
        command.env(CHILD, "1");
        for variable in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
            command.env(variable, &url);
        }
        command
            .env("NO_PROXY", "")
            .env("no_proxy", "")
            .kill_on_drop(true);
        tokio::select! {
            result = command.status() => assert!(result.expect("run signed restart test subprocess").success()),
            _ = proxy.accept() => panic!("the loopback restart contacted the configured proxy"),
        }
        return;
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind loopback fixture");
    let address = listener.local_addr().expect("fixture address");
    let credential = format!("gobby-agent-v1.{PAYLOAD}.{SIGNATURE}");
    let wire_token = credential.clone();
    let server = tokio::spawn(async move {
        let (mut challenge, _) = listener.accept().await.expect("accept nonce request");
        let (headers, body) = read_fixture_request(&mut challenge).await;
        assert!(headers.starts_with("POST /api/runtime/signed-request/nonce HTTP/1.1\r\n"));
        assert!(
            serde_json::from_str::<serde_json::Value>(&body).ok()
                == Some(json!({"payload": PAYLOAD}))
        );
        assert_no_token(&headers, &body, &wire_token);
        reply(
            &mut challenge,
            "200 OK",
            "",
            &json!({"nonce": NONCE}).to_string(),
        )
        .await;
        drop(challenge);

        let (mut restart, _) = listener.accept().await.expect("accept restart request");
        let (headers, body) = read_fixture_request(&mut restart).await;
        assert!(
            headers.starts_with("POST /api/admin/restart?force=false&terminals=true HTTP/1.1\r\n")
        );
        assert!(body.is_empty());
        assert_no_token(&headers, &body, &wire_token);
        let header = |expected: &str| {
            headers.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case(expected).then_some(value.trim())
            })
        };
        assert_eq!(header("x-gobby-signed-payload"), Some(PAYLOAD));
        assert_eq!(header("x-gobby-signed-nonce"), Some(NONCE));
        assert_eq!(header("x-gobby-signed-mac"), Some(MAC));
        reply(
            &mut restart,
            "200 OK",
            "",
            &json!({"status": "restarting"}).to_string(),
        )
        .await;
        drop(restart);
        assert!(timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err());
    });

    let response = send_restart(address, &credential, false, true)
        .await
        .expect("send one signed seat restart");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    timeout(Duration::from_secs(1), server)
        .await
        .expect("fixture finished")
        .expect("fixture assertions passed");
}

fn assert_no_token(headers: &str, body: &str, token: &str) {
    assert!(!headers.to_ascii_lowercase().contains("authorization:"));
    for secret in [token, SIGNATURE] {
        assert!(
            !headers.contains(secret) && !body.contains(secret),
            "credential leaked"
        );
    }
}

#[tokio::test]
async fn a_failed_nonce_sends_no_restart() {
    for (status, extra_headers, body) in [
        ("403 Forbidden", "", "{}"),
        ("200 OK", "", "{\"nonce\":0}"),
        ("307 Temporary Redirect", "Location: /unexpected\r\n", "{}"),
    ] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind loopback fixture");
        let address = listener.local_addr().expect("fixture address");
        let credential = format!("gobby-agent-v1.{PAYLOAD}.{SIGNATURE}");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept nonce request");
            let (headers, _) = read_fixture_request(&mut stream).await;
            assert!(headers.starts_with("POST /api/runtime/signed-request/nonce HTTP/1.1\r\n"));
            reply(&mut stream, status, extra_headers, body).await;
            drop(stream);
            assert!(timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err());
        });
        assert!(send_restart(address, &credential, false, true)
            .await
            .is_err());
        timeout(Duration::from_secs(1), server)
            .await
            .expect("fixture received the nonce request")
            .expect("fixture assertions passed");
    }
}
