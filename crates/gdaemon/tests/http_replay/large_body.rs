//! The send-time large body: a placeholder in the corpus, the generated text on the wire.
//!
//! A recorded case holds `@large_body:<bytes>@` where it sends a large text value. The
//! self-replay expands each placeholder into the generated text of that many bytes before the
//! request leaves and before the stub answers the recording, and contracts the observed answer
//! back to the placeholder, so no corpus file holds the large text itself. The Python recorder
//! and replay generate the same bytes.

use std::collections::BTreeSet;

use serde_json::Value;

/// The size of the large text a tasks write case sends.
pub(super) const LARGE_BODY_BYTES: usize = 1_048_576;

/// The placeholder a case writes for a generated text of `size` bytes.
pub(super) fn placeholder(size: usize) -> String {
    format!("@large_body:{size}@")
}

/// The sizes of every placeholder held anywhere in `value`.
pub(super) fn sizes(_value: &Value) -> BTreeSet<usize> {
    BTreeSet::new()
}

/// `value` with every placeholder replaced by its generated text.
pub(super) fn expand(value: Value) -> Value {
    value
}

/// `value` with every generated text of one of `lengths` made its placeholder again.
pub(super) fn contract(value: Value, _lengths: &BTreeSet<usize>) -> Value {
    value
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::{LARGE_BODY_BYTES, contract, expand, placeholder, sizes};
    use crate::http_replay::differential::send_request;

    const UNIT_TEXT: &str = "synthetic large body text. ";
    const SMALL: usize = 40;

    /// The generated text of `size` bytes, built here from the unit alone.
    fn generated(size: usize) -> String {
        UNIT_TEXT.repeat(size / UNIT_TEXT.len() + 1)[..size].to_owned()
    }

    fn strings(value: &Value) -> Vec<&str> {
        match value {
            Value::String(text) => vec![text.as_str()],
            Value::Array(items) => items.iter().flat_map(strings).collect(),
            Value::Object(map) => map.values().flat_map(strings).collect(),
            _ => Vec::new(),
        }
    }

    #[test]
    fn the_placeholder_expands_to_the_generated_text() {
        for size in [LARGE_BODY_BYTES, SMALL] {
            let template =
                json!({"title": "Synthetic large task", "description": placeholder(size)});

            let expanded = expand(template);
            let text = expanded["description"]
                .as_str()
                .unwrap_or_default()
                .to_owned();

            assert!(
                expanded
                    == json!({"title": "Synthetic large task", "description": generated(size)}),
                "a {size}-byte placeholder expands to {} characters: {:?}",
                text.len(),
                &text[..text.len().min(60)]
            );
        }
    }

    #[test]
    fn an_embedded_placeholder_expands_inside_its_text() {
        let held = json!([format!("before {} after", placeholder(SMALL))]);

        let expanded = expand(held);

        assert_eq!(
            expanded,
            json!([format!("before {} after", generated(SMALL))]),
            "the embedded placeholder is not expanded"
        );
    }

    #[test]
    fn the_sizes_of_a_request_are_its_placeholders() {
        let request = json!({
            "headers": {"X-Synthetic": placeholder(SMALL)},
            "body": {"title": "Synthetic", "description": placeholder(LARGE_BODY_BYTES)},
        });

        let found = sizes(&request);
        let none = sizes(&json!({"body": {"title": "Synthetic"}}));

        assert_eq!(found, BTreeSet::from([SMALL, LARGE_BODY_BYTES]));
        assert!(
            none.is_empty(),
            "a request without a placeholder has sizes {none:?}"
        );
    }

    #[test]
    fn contract_returns_each_exact_echo_to_its_placeholder() {
        let text = generated(LARGE_BODY_BYTES);
        let marker = placeholder(LARGE_BODY_BYTES);
        let altered = format!("{}!", &text[..text.len() - 1]);
        let truncated = text[..1000].to_owned();
        let observed = json!({
            "response": {"body": {"description": text, "summary": truncated}},
            "frames": [json!({"task": {"description": text}}).to_string(), altered],
        });
        let expected = json!({
            "response": {"body": {"description": marker, "summary": truncated}},
            "frames": [json!({"task": {"description": marker}}).to_string(), altered],
        });

        let contracted = contract(observed, &BTreeSet::from([LARGE_BODY_BYTES]));
        let longest = strings(&contracted).iter().map(|item| item.len()).max();

        assert!(
            contracted == expected,
            "after contraction the longest text is {longest:?} characters"
        );
    }

    /// A one-request HTTP listener that answers `{}` and returns the bytes it read.
    async fn capture_one() -> (std::net::SocketAddr, tokio::task::JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind capture");
        let addr = listener.local_addr().expect("capture addr");
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut read = Vec::new();
            let mut chunk = [0_u8; 65_536];
            loop {
                let count = stream.read(&mut chunk).await.expect("read request");
                read.extend_from_slice(&chunk[..count]);
                let text = String::from_utf8_lossy(&read);
                let complete = text.find("\r\n\r\n").is_some_and(|end| {
                    let length = text[..end]
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .and_then(|digits| digits.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    read.len() >= end + 4 + length
                });
                if count == 0 || complete {
                    break;
                }
            }
            let answer = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
            stream.write_all(answer).await.expect("answer");
            read
        });
        (addr, task)
    }

    #[tokio::test]
    async fn an_expanded_request_sends_the_generated_text_on_the_wire() {
        let request = json!({
            "method": "POST",
            "path": "/api/tasks",
            "query": {},
            "headers": {},
            "body": {"title": "Synthetic large task", "description": placeholder(LARGE_BODY_BYTES)},
        });
        let (addr, captured) = capture_one().await;

        let (status, _headers, _body) = send_request(addr, &expand(request), false)
            .await
            .expect("send the request");
        let read = String::from_utf8(captured.await.expect("capture task")).expect("UTF-8");

        assert!(
            read.contains(&generated(LARGE_BODY_BYTES)),
            "the wire carried {} bytes without the generated text",
            read.len()
        );
        assert_eq!(status, 200, "the capture listener answered {status}");
    }
}
