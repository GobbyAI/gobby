//! The send-time large body: a placeholder in the corpus, the generated text on the wire.
//!
//! A recorded case holds `@large_body:<bytes>@` where it sends a large text value. Every replay
//! leg, through `body_placeholders.rs`, expands each placeholder into the generated text of that
//! many bytes before the request leaves and before a stub answers the recording, and contracts
//! the observed answer back to the placeholder, so no corpus file holds the large text itself.
//! The Python recorder and replay generate the same bytes.

use std::collections::BTreeSet;

use serde_json::Value;

/// The size of the large text a tasks write case sends.
pub(super) const LARGE_BODY_BYTES: usize = 1_048_576;

/// The ASCII unit the generated text repeats; the Python generator uses the same unit.
const UNIT_TEXT: &str = "synthetic large body text. ";

const PREFIX: &str = "@large_body:";

/// The placeholder a case writes for a generated text of `size` bytes.
pub(super) fn placeholder(size: usize) -> String {
    format!("{PREFIX}{size}@")
}

/// The generated text of `size` bytes: the unit repeated and cut to the size.
fn generated(size: usize) -> String {
    UNIT_TEXT.repeat(size / UNIT_TEXT.len() + 1)[..size].to_owned()
}

/// Each placeholder in `text` as its byte range and size, in order.
fn placeholders(text: &str) -> Vec<(usize, usize, usize)> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(offset) = text[from..].find(PREFIX) {
        let start = from + offset;
        let digits_start = start + PREFIX.len();
        let digits = text[digits_start..]
            .find(|c: char| !c.is_ascii_digit())
            .map_or(&text[digits_start..], |end| {
                &text[digits_start..digits_start + end]
            });
        let end = digits_start + digits.len();
        let closed = text[end..].starts_with('@');
        match digits.parse::<usize>() {
            Ok(size) if closed && size > 0 && !digits.starts_with('0') => {
                found.push((start, end + 1, size));
                from = end + 1;
            }
            _ => from = digits_start,
        }
    }
    found
}

fn each_text(value: &Value, visit: &mut impl FnMut(&str)) {
    match value {
        Value::String(text) => visit(text),
        Value::Array(items) => items.iter().for_each(|item| each_text(item, visit)),
        Value::Object(map) => map.values().for_each(|item| each_text(item, visit)),
        _ => {}
    }
}

fn map_texts(value: Value, change: &impl Fn(String) -> String) -> Value {
    match value {
        Value::String(text) => Value::String(change(text)),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| map_texts(item, change))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, item)| (key, map_texts(item, change)))
                .collect(),
        ),
        other => other,
    }
}

/// The sizes of every placeholder held anywhere in `value`.
pub(super) fn sizes(value: &Value) -> BTreeSet<usize> {
    let mut found = BTreeSet::new();
    each_text(value, &mut |text| {
        found.extend(placeholders(text).into_iter().map(|(_, _, size)| size));
    });
    found
}

/// `value` with every placeholder replaced by its generated text.
pub(super) fn expand(value: Value) -> Value {
    map_texts(value, &|text| {
        let found = placeholders(&text);
        if found.is_empty() {
            return text;
        }
        let mut expanded = String::with_capacity(text.len());
        let mut at = 0;
        for (start, end, size) in found {
            expanded.push_str(&text[at..start]);
            expanded.push_str(&generated(size));
            at = end;
        }
        expanded.push_str(&text[at..]);
        expanded
    })
}

/// `value` with every generated text of one of `lengths` made its placeholder again. Only exact
/// copies are replaced, longest first, so a shorter generated text (a prefix of a longer one)
/// never splits it; an altered or truncated echo is kept as observed.
pub(super) fn contract(value: Value, lengths: &BTreeSet<usize>) -> Value {
    if lengths.is_empty() {
        return value;
    }
    let texts: Vec<(String, String)> = lengths
        .iter()
        .rev()
        .map(|&size| (generated(size), placeholder(size)))
        .collect();
    map_texts(value, &|mut text| {
        for (long, marker) in &texts {
            if text.len() >= long.len() && text.contains(long.as_str()) {
                text = text.replace(long.as_str(), marker);
            }
        }
        text
    })
}

/// The request a self-replay sends and the recording its stub answers, both expanded, and the
/// placeholder sizes the observed answer is contracted with.
pub(super) fn expanded_exchange(
    request: &Value,
    recording: Value,
) -> (Value, Value, BTreeSet<usize>) {
    let lengths = sizes(request);
    if lengths.is_empty() {
        return (request.clone(), recording, lengths);
    }
    (expand(request.clone()), expand(recording), lengths)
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
