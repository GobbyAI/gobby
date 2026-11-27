//! The send-time base64url-JSON placeholder: clear fields in the corpus, the encoded value on the
//! wire.
//!
//! A recorded case holds `{"@b64json": {<clear fields>}}`, optionally with a literal `"prefix"`,
//! where it sends a base64url-JSON value, and `{"@b64json_raw": "<text>"}` where it sends literal
//! text encoded on purpose. The self-replay expands each placeholder before the request leaves and
//! before the stub answers the recording, writing the JSON exactly as Python's
//! `json.dumps(value, sort_keys=True, separators=(",", ":"))` does (keys sorted at every level,
//! `\uXXXX` escapes in lowercase hex for every character outside printable ASCII) and dropping
//! the padding. The stub answers the recording with every placeholder expanded, declared or not.
//! The answer values a case names under `b64json_answers` are contracted back to the clear form
//! only when both replays can hold that form (every string valid Unicode: a lone surrogate escape,
//! which `serde_json` cannot hold, is kept as answered) and re-encoding it gives back the same
//! bytes. The Python recorder and replay (`tests/contracts/b64json_placeholder.py`) expand and contract identically, by the
//! shared vectors in `tests/contracts/b64json_vectors.json`. The module names no route, tool or
//! skill.

use serde_json::Value;

/// The optional key of a placeholder whose value is written before the encoded part.
pub(super) const PREFIX_KEY: &str = "prefix";
/// The case key that names the answer pointers to contract (Python `ANSWERS_KEY`).
pub(super) const ANSWERS_KEY: &str = "b64json_answers";

/// A placeholder that cannot be encoded byte-exact in both replays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PlaceholderError(pub(super) String);

/// `value` with every placeholder replaced by its encoded text.
pub(super) fn expand(value: Value) -> Result<Value, PlaceholderError> {
    Ok(value)
}

/// `document` with each canonical encoded value at `pointers` made its clear form again.
pub(super) fn contract(document: Value, pointers: &[String]) -> Value {
    let _ = pointers;
    document
}

/// A case's request and the recording its stub answers, each with every placeholder expanded.
pub(super) fn expanded_exchange(
    request: &Value,
    recording: Value,
) -> Result<(Value, Value), PlaceholderError> {
    Ok((expand(request.clone())?, expand(recording)?))
}

/// An observed `response` with the answers at `pointers` contracted; each pointer addresses the
/// comparison document, so it starts with `/response`.
pub(super) fn contracted_response(response: Value, pointers: &[String]) -> Value {
    let mut document = contract(serde_json::json!({ "response": response }), pointers);
    document["response"].take()
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};

    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::body::Incoming;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper::{Request, Response};
    use hyper_util::rt::TokioIo;
    use serde_json::{Map, Value, json};
    use tokio::net::TcpListener;

    use super::{ANSWERS_KEY, PREFIX_KEY, PlaceholderError, contract, expand};
    use crate::http_replay::corpus::{Case, parse_case};
    use crate::http_replay::corpus_pilot::V3_KEY_ORDER;
    use crate::http_replay::{
        Replay, Transports, classify, expanded, no_waivers, observe, open_window, v3_case,
    };

    /// The pointer each round-trip and passthrough vector's value is held at.
    const VALUE_POINTER: &str = "/response/value";
    /// The vectors the shared file holds; the Python test pins the same count.
    const VECTOR_COUNT: usize = 42;
    /// The answer pointer the echo case declares.
    const TITLE_POINTER: &str = "/response/body/title";
    /// The answer pointer the self-replay case masks and leaves undeclared.
    const DESCRIPTION_POINTER: &str = "/response/body/description";

    fn vectors() -> Vec<Value> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/contracts/b64json_vectors.json");
        let file: Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read vectors")).expect("json");
        file["vectors"].as_array().expect("vectors").clone()
    }

    fn vector(id: &str) -> Value {
        vectors()
            .into_iter()
            .find(|vector| vector["id"] == id)
            .expect("the vector is present")
    }

    fn held(value: Value) -> Value {
        json!({"response": {"value": value}})
    }

    /// The clear form contraction writes back: the clear fields and a non-empty prefix only.
    fn contracted_placeholder(placeholder: &Value) -> Value {
        let mut found = placeholder.as_object().cloned().unwrap_or_default();
        if found.get(PREFIX_KEY).is_some_and(|prefix| prefix == "") {
            found.remove(PREFIX_KEY);
        }
        Value::Object(found)
    }

    fn shown(value: &Value) -> String {
        value.to_string().chars().take(60).collect()
    }

    /// Why `vector` does not replay through `b64_json.rs`, or `None` when it does.
    fn replay_problem(vector: &Value) -> Option<String> {
        let pointers = [VALUE_POINTER.to_owned()];
        match vector["kind"].as_str().unwrap_or_default() {
            kind @ ("round_trip" | "raw") => {
                let sent = match expand(json!({"value": vector["placeholder"].clone()})) {
                    Ok(expanded) => expanded["value"].clone(),
                    Err(PlaceholderError(detail)) => return Some(format!("refused: {detail}")),
                };
                if sent != vector["encoded"] {
                    return Some(format!("expands to {}", shown(&sent)));
                }
                let expected = if kind == "round_trip" {
                    contracted_placeholder(&vector["placeholder"])
                } else {
                    sent.clone()
                };
                (contract(held(sent), &pointers) != held(expected))
                    .then(|| "does not contract back".to_owned())
            }
            "passthrough" => {
                let kept = held(vector["value"].clone());
                (contract(kept.clone(), &pointers) != kept)
                    .then(|| "changed by contraction".to_owned())
            }
            "document" => {
                let declared: Vec<String> = vector["pointers"]
                    .as_array()
                    .expect("pointers")
                    .iter()
                    .map(|pointer| pointer.as_str().expect("pointer").to_owned())
                    .collect();
                (contract(vector["document"].clone(), &declared) != vector["contracted"])
                    .then(|| "contracts to another document".to_owned())
            }
            "expand" => match expand(vector["template"].clone()) {
                Ok(found) if found == vector["expanded"] => None,
                Ok(found) => Some(format!("expands to {}", shown(&found))),
                Err(PlaceholderError(detail)) => Some(format!("refused: {detail}")),
            },
            "refused" => expand(vector["template"].clone())
                .is_ok()
                .then(|| "is not refused".to_owned()),
            other => Some(format!("unknown kind {other:?}")),
        }
    }

    #[test]
    fn b64json_vectors_replay_through_b64_json_rs() {
        let vectors = vectors();
        let problems: Vec<String> = vectors
            .iter()
            .filter_map(|vector| {
                replay_problem(vector).map(|problem| format!("{}: {problem}", vector["id"]))
            })
            .collect();

        assert_eq!(
            vectors.len(),
            VECTOR_COUNT,
            "the vector file has 42 vectors"
        );
        assert!(
            problems.is_empty(),
            "{} vectors do not replay: {problems:?}",
            problems.len()
        );
    }

    /// The large-body create case sending a cursor-shaped value as its title, its answer echoing
    /// the clear form at the title pointer. `description` is its answer's description: the clear
    /// text, or an undeclared placeholder the case masks.
    fn echo_value(placeholder: &Value, description: &Value) -> Value {
        let (mut value, _) = v3_case("tasks_http_create_large_body.json");
        value["name"] = json!("tasks_http_create_b64json_echo");
        value["request"]["body"]["title"] = placeholder.clone();
        value["request"]["body"]["description"] = json!("synthetic description");
        value["response"]["body"]["title"] = placeholder.clone();
        value["response"]["body"]["description"] = description.clone();
        if description != "synthetic description" {
            value["mask"] = json!([DESCRIPTION_POINTER]);
        }
        value
    }

    /// The echo case as the loader reads it: the declared answer pointers sit in the loader's key
    /// order. The end-to-end tests set the parsed declaration directly, so a refusing loader
    /// fails only `the_loader_admits_declared_answer_pointers`.
    fn declared(mut value: Value) -> Value {
        value[ANSWERS_KEY] = json!([TITLE_POINTER]);
        let mut ordered = Map::new();
        for key in V3_KEY_ORDER {
            if key == "mask" {
                ordered.insert(ANSWERS_KEY.to_owned(), value[ANSWERS_KEY].clone());
            }
            if let Some(item) = value.get(key) {
                ordered.insert(key.to_owned(), item.clone());
            }
        }
        Value::Object(ordered)
    }

    /// The body of the last request a backend read, if any request reached it.
    type Received = Arc<Mutex<Option<Vec<u8>>>>;

    /// An HTTP backend that keeps each request's body and answers the status and body of `answer`.
    async fn keeping_backend(answer: &Value) -> (SocketAddr, Received) {
        let status = u16::try_from(answer["status"].as_u64().expect("status")).expect("u16");
        let body = Bytes::from(serde_json::to_vec(&answer["body"]).expect("answer body"));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("backend addr");
        let received = Received::default();
        let kept = received.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (kept, body) = (kept.clone(), body.clone());
                tokio::spawn(async move {
                    let service = service_fn(move |request: Request<Incoming>| {
                        let (kept, body) = (kept.clone(), body.clone());
                        async move {
                            let read = request.into_body().collect().await.map(|b| b.to_bytes());
                            *kept.lock().expect("received") = read.ok().map(|bytes| bytes.to_vec());
                            let response = Response::builder()
                                .status(status)
                                .header("content-type", "application/json")
                                .body(Full::new(body))
                                .expect("backend response");
                            Ok::<_, Infallible>(response)
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        (addr, received)
    }

    /// The echo case loaded without its declaration, then declaring the title pointer as the
    /// loader will once it reads `b64json_answers`.
    fn echo_case(placeholder: &Value, description: &Value) -> Case {
        let mut case = parse_case(&echo_value(placeholder, description))
            .expect("the undeclared echo case loads");
        case.b64json_answers = vec![TITLE_POINTER.to_owned()];
        case
    }

    #[test]
    fn the_loader_admits_declared_answer_pointers() {
        let placeholder = vector("RT_PREFIX")["placeholder"].clone();
        let value = declared(echo_value(&placeholder, &json!("synthetic description")));

        let parsed = parse_case(&value).map(|case| case.b64json_answers);

        assert_eq!(
            parsed,
            Ok(vec![TITLE_POINTER.to_owned()]),
            "the loader did not keep the declared pointers"
        );
    }

    #[tokio::test]
    async fn a_b64json_case_sends_the_encoded_value_and_observes_its_clear_form() {
        // The backend answers the encoded value, as the daemon echoes the text it stored, so the
        // observation holds the clear form only if `observe` contracts the declared answer.
        let round_trip = vector("RT_PREFIX");
        let placeholder = round_trip["placeholder"].clone();
        let case = echo_case(&placeholder, &json!("synthetic description"));
        let window = open_window();
        let mut answer = case.response.clone().expect("a response");
        answer["body"]["title"] = round_trip["encoded"].clone();
        let (backend, received) = keeping_backend(&expanded(answer, &window)).await;
        let mut transports = Transports::recorded();
        transports.http_backend = Some(backend);
        let home = tempfile::tempdir().expect("home");

        let observed = observe(&case, home.path(), &window, &transports)
            .await
            .expect("observe");
        let read = received
            .lock()
            .expect("received")
            .clone()
            .unwrap_or_default();
        let sent: Value = serde_json::from_slice(&read).unwrap_or(Value::Null);
        let replay = classify(&case, &no_waivers(), &observed, &window);

        assert_eq!(
            sent["title"],
            round_trip["encoded"],
            "the wire carried {}",
            shown(&sent["title"])
        );
        assert_eq!(
            observed.response["body"]["title"], placeholder,
            "the observed title is not its clear form"
        );
        assert!(
            matches!(replay, Ok(Replay::Match)),
            "the case replays: {replay:?}"
        );
    }

    #[tokio::test]
    async fn a_b64json_case_self_replays_through_the_recorded_stub() {
        // The stub answers the recording with every placeholder expanded: the undeclared, masked
        // description is observed encoded, and the declared title holds its clear form again, as a
        // committed case's self-replay does.
        let placeholder = vector("RT_PREFIX")["placeholder"].clone();
        let undeclared = vector("RT_CURSOR");
        let case = echo_case(&placeholder, &undeclared["placeholder"]);
        let window = open_window();
        let home = tempfile::tempdir().expect("home");

        let observed = observe(&case, home.path(), &window, &Transports::recorded())
            .await
            .expect("observe");
        let replay = classify(&case, &no_waivers(), &observed, &window);

        assert_eq!(
            observed.response["body"]["description"],
            undeclared["encoded"],
            "the stub answered {}",
            shown(&observed.response["body"]["description"])
        );
        assert_eq!(
            observed.response["body"]["title"], placeholder,
            "the self-replayed title is not its clear form"
        );
        assert!(
            matches!(replay, Ok(Replay::Match)),
            "the case self-replays: {replay:?}"
        );
    }
}
