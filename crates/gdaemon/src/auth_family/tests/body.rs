//! Auth JSON bodies: the stated 2 MiB limit with axum's own 413 and 400, and FastAPI's
//! decode and validation answers for `LoginRequest`, `MintKeyRequest` and
//! `BootstrapKeyRequest`.
//!
//! Python reads the body before any dependency (`fastapi/routing.py:401-449` in the
//! installed FastAPI): JSON is decoded only for an `application/json` or `+json` content
//! type, a decode error answers 422 `json_invalid` with Python's `json` message and
//! character position, an undecodable byte sequence answers 400, and the model's pydantic
//! errors answer 422 in field order. Every expected answer below is the byte-exact
//! response FastAPI gave for the same request against the real models
//! (`src/gobby/servers/routes/auth.py:86-91`, `src/gobby/servers/routes/api_keys.py:54-64`),
//! captured through a TestClient app whose success answer is `{"ok":<model_dump>}`.

use std::io;

use axum::body::{Body, Bytes};
use axum::extract::FromRequest;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use serde_json::{Value, json};

use crate::auth_family::body::{
    AUTH_JSON_BODY_LIMIT, BootstrapKeyRequest, LoginRequest, MintKeyRequest, read_request_body,
};

const JSON: Option<&str> = Some("application/json");
/// axum's buffering rejections render `"Failed to buffer the request body: <source>"`
/// (axum-core 0.5.6 `extract/rejection.rs:40-54` with the composite rejection's `Display`).
const AXUM_OVER_LIMIT_TEXT: &[u8] = b"Failed to buffer the request body: length limit exceeded";
const AXUM_RESET_TEXT: &[u8] = b"Failed to buffer the request body: connection reset";
const AXUM_TEXT_PLAIN: &str = "text/plain; charset=utf-8";

/// One request and FastAPI's answer: model, content type, body, status, response body.
type Row = (
    &'static str,
    Option<&'static str>,
    &'static [u8],
    u16,
    &'static [u8],
);

/// Status, content type and body bytes of an answer.
async fn parts(response: Response) -> (StatusCode, Option<String>, Vec<u8>) {
    let status = response.status();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .map(|value| value.to_str().expect("an ASCII content type").to_owned());
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the answer's body");
    (status, content_type, bytes.to_vec())
}

fn content_type(value: Option<&str>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Some(value) = value {
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_str(value).expect("a header value"),
        );
    }
    headers
}

fn compact(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).expect("serialize")
}

/// The answer the probe app gave: the validated model as `{"ok":<model_dump>}`, or the
/// refusal the reader or the model gave.
async fn answer(
    model: &str,
    content: Option<&str>,
    body: Body,
) -> (StatusCode, Option<String>, Vec<u8>) {
    let read = match read_request_body(&content_type(content), body).await {
        Ok(read) => read,
        Err(refusal) => return parts(*refusal).await,
    };
    let dumped = match model {
        "login" => read.validate::<LoginRequest>().map(|req| {
            json!({"email": req.email, "password": req.password, "remember_me": req.remember_me})
        }),
        "mint" => read.validate::<MintKeyRequest>().map(|req| json!({"label": req.label})),
        "bootstrap" => read.validate::<BootstrapKeyRequest>().map(|req| {
            json!({
                "email": req.email,
                "password": req.password,
                "machine_id": req.machine_id.to_string(),
                "hostname": req.hostname,
                "os": req.os,
                "label": req.label,
            })
        }),
        other => panic!("no model {other}"),
    };
    match dumped {
        Ok(model) => (
            StatusCode::OK,
            Some("application/json".to_owned()),
            compact(&json!({ "ok": model })),
        ),
        Err(refusal) => parts(*refusal).await,
    }
}

/// Every row whose answer differs from FastAPI's, as `request: got … want …` lines.
async fn mismatches(rows: &[Row]) -> Vec<String> {
    let mut found = Vec::new();
    for &(model, content, body, status, expected) in rows {
        let got = answer(model, content, Body::from(body)).await;
        let want = (
            StatusCode::from_u16(status).expect("a status"),
            Some("application/json".to_owned()),
            expected.to_vec(),
        );
        if got != want {
            found.push(format!(
                "{model} {content:?} {}: got {} {:?} {} want {} {}",
                String::from_utf8_lossy(body),
                got.0,
                got.1,
                String::from_utf8_lossy(&got.2),
                want.0,
                String::from_utf8_lossy(&want.2),
            ));
        }
    }
    found
}

/// A `MintKeyRequest` body of exactly `len` bytes: `{"label":"aaa…"}`.
fn padded_mint(len: usize) -> Vec<u8> {
    let mut body = br#"{"label":""#.to_vec();
    body.resize(len - 2, b'a');
    body.extend_from_slice(br#""}"#);
    assert_eq!(body.len(), len);
    body
}

/// `bytes` as a stream of 64 KiB chunks with no size hint.
fn chunked(bytes: Vec<u8>) -> Body {
    let chunks: Vec<Result<Bytes, io::Error>> = bytes
        .chunks(64 * 1024)
        .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
        .collect();
    Body::from_stream(stream::iter(chunks))
}

/// A body that yields a fragment, then fails as a reset connection does.
fn broken() -> Body {
    let items: Vec<Result<Bytes, io::Error>> = vec![
        Ok(Bytes::from_static(br#"{"label""#)),
        Err(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "connection reset",
        )),
    ];
    Body::from_stream(stream::iter(items))
}

/// axum's own answer to buffering `body` through its `Bytes` extractor, which applies the
/// same 2 MiB default.
async fn axum_answer(body: Body) -> (StatusCode, Option<String>, Vec<u8>) {
    match Bytes::from_request(Request::new(body), &()).await {
        Ok(bytes) => (StatusCode::OK, None, bytes.to_vec()),
        Err(rejection) => parts(rejection.into_response()).await,
    }
}

#[tokio::test]
async fn at_limit_accepted() {
    assert_eq!(AUTH_JSON_BODY_LIMIT, 2_097_152);
    let body = padded_mint(AUTH_JSON_BODY_LIMIT);
    let label = "a".repeat(AUTH_JSON_BODY_LIMIT - 12);

    let (status, _, accepted) = axum_answer(Body::from(body.clone())).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "axum's default accepts the same body"
    );
    assert_eq!(accepted, body);

    for (shape, sent) in [
        ("whole", Body::from(body.clone())),
        ("chunked", chunked(body.clone())),
    ] {
        let read = read_request_body(&content_type(JSON), sent)
            .await
            .unwrap_or_else(|_| panic!("a {shape} body of exactly the limit is read"));
        let model = read
            .validate::<MintKeyRequest>()
            .unwrap_or_else(|_| panic!("a {shape} body of exactly the limit validates"));
        assert_eq!(model.label.len(), label.len(), "{shape}");
        assert!(model.label == label, "{shape}");
    }
}

#[tokio::test]
async fn one_over_413_text_plain() {
    let body = padded_mint(AUTH_JSON_BODY_LIMIT + 1);
    let axum = axum_answer(Body::from(body.clone())).await;
    assert_eq!(
        axum,
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            Some(AXUM_TEXT_PLAIN.to_owned()),
            AXUM_OVER_LIMIT_TEXT.to_vec()
        ),
        "axum's own 413"
    );

    // The limit decides before the content type is read: a body FastAPI would not decode
    // as JSON is refused the same way.
    for (shape, content, sent) in [
        ("whole", JSON, Body::from(body.clone())),
        ("chunked", JSON, chunked(body.clone())),
        ("text/plain", Some("text/plain"), Body::from(body.clone())),
    ] {
        let refusal = read_request_body(&content_type(content), sent)
            .await
            .expect_err("one byte over the limit is refused");
        assert_eq!(parts(*refusal).await, axum, "{shape}");
    }
}

#[tokio::test]
async fn failed_read_400() {
    let axum = axum_answer(broken()).await;
    assert_eq!(
        axum,
        (
            StatusCode::BAD_REQUEST,
            Some(AXUM_TEXT_PLAIN.to_owned()),
            AXUM_RESET_TEXT.to_vec()
        ),
        "axum's own 400"
    );
    let refusal = read_request_body(&content_type(JSON), broken())
        .await
        .expect_err("a failed read is refused");
    assert_eq!(parts(*refusal).await, axum);
}

/// Python's `json` decoder messages and character positions as FastAPI's 422
/// `json_invalid` (`fastapi/routing.py:427-441`): `loc` is `["body", e.pos]`, counted in
/// characters of the decoded text, so the `é` row counts one.
#[tokio::test]
async fn syntax_error_422_shape() {
    const ROWS: &[Row] = &[
        ("mint", Some("application/json"), b"{\"label\":\"a\"", 422, b"{\"detail\":[{\"type\":\"json_invalid\",\"loc\":[\"body\",12],\"msg\":\"JSON decode error\",\"input\":{},\"ctx\":{\"error\":\"Expecting ',' delimiter\"}}]}"),
        ("mint", Some("application/json"), b"{\"label\":\"a\",}", 422, b"{\"detail\":[{\"type\":\"json_invalid\",\"loc\":[\"body\",12],\"msg\":\"JSON decode error\",\"input\":{},\"ctx\":{\"error\":\"Illegal trailing comma before end of object\"}}]}"),
        ("mint", Some("application/json"), b"[1,]", 422, b"{\"detail\":[{\"type\":\"json_invalid\",\"loc\":[\"body\",2],\"msg\":\"JSON decode error\",\"input\":{},\"ctx\":{\"error\":\"Illegal trailing comma before end of array\"}}]}"),
        ("mint", Some("application/json"), b"{bad", 422, b"{\"detail\":[{\"type\":\"json_invalid\",\"loc\":[\"body\",1],\"msg\":\"JSON decode error\",\"input\":{},\"ctx\":{\"error\":\"Expecting property name enclosed in double quotes\"}}]}"),
        ("mint", Some("application/json"), b"{\"label\" \"a\"}", 422, b"{\"detail\":[{\"type\":\"json_invalid\",\"loc\":[\"body\",9],\"msg\":\"JSON decode error\",\"input\":{},\"ctx\":{\"error\":\"Expecting ':' delimiter\"}}]}"),
        ("mint", Some("application/json"), b"{\"label\":}", 422, b"{\"detail\":[{\"type\":\"json_invalid\",\"loc\":[\"body\",9],\"msg\":\"JSON decode error\",\"input\":{},\"ctx\":{\"error\":\"Expecting value\"}}]}"),
        ("mint", Some("application/json"), b"{\"label\":\"a\"} x", 422, b"{\"detail\":[{\"type\":\"json_invalid\",\"loc\":[\"body\",14],\"msg\":\"JSON decode error\",\"input\":{},\"ctx\":{\"error\":\"Extra data\"}}]}"),
        ("mint", Some("application/json"), b"{\"label\":\"a", 422, b"{\"detail\":[{\"type\":\"json_invalid\",\"loc\":[\"body\",9],\"msg\":\"JSON decode error\",\"input\":{},\"ctx\":{\"error\":\"Unterminated string starting at\"}}]}"),
        ("mint", Some("application/json"), b"{\"label\":\"a\x01\"}", 422, b"{\"detail\":[{\"type\":\"json_invalid\",\"loc\":[\"body\",11],\"msg\":\"JSON decode error\",\"input\":{},\"ctx\":{\"error\":\"Invalid control character at\"}}]}"),
        ("mint", Some("application/json"), b"{\"label\":\"\\q\"}", 422, b"{\"detail\":[{\"type\":\"json_invalid\",\"loc\":[\"body\",10],\"msg\":\"JSON decode error\",\"input\":{},\"ctx\":{\"error\":\"Invalid \\\\escape\"}}]}"),
        ("mint", Some("application/json"), b"{\"label\":\"\\u12\"}", 422, b"{\"detail\":[{\"type\":\"json_invalid\",\"loc\":[\"body\",11],\"msg\":\"JSON decode error\",\"input\":{},\"ctx\":{\"error\":\"Invalid \\\\uXXXX escape\"}}]}"),
        ("mint", Some("application/json"), b"   ", 422, b"{\"detail\":[{\"type\":\"json_invalid\",\"loc\":[\"body\",3],\"msg\":\"JSON decode error\",\"input\":{},\"ctx\":{\"error\":\"Expecting value\"}}]}"),
        ("mint", Some("application/json"), b"{\"label\":\"\xc3\xa9\",}", 422, b"{\"detail\":[{\"type\":\"json_invalid\",\"loc\":[\"body\",12],\"msg\":\"JSON decode error\",\"input\":{},\"ctx\":{\"error\":\"Illegal trailing comma before end of object\"}}]}"),
    ];
    let wrong = mismatches(ROWS).await;
    assert!(
        wrong.is_empty(),
        "{} of {} rows differ from FastAPI:\n{}",
        wrong.len(),
        ROWS.len(),
        wrong.join("\n")
    );
}

/// A JSON body whose bytes do not decode answers FastAPI's 400 with its JSON detail, not
/// a 422 (`fastapi/routing.py:445-449`: the `UnicodeDecodeError` is not a
/// `JSONDecodeError`).
#[tokio::test]
async fn undecodable_body_400_fastapi_detail() {
    const ROWS: &[Row] = &[(
        "mint",
        Some("application/json"),
        b"{\"label\":\"\xff\"}",
        400,
        b"{\"detail\":\"There was an error parsing the body\"}",
    )];
    let wrong = mismatches(ROWS).await;
    assert!(
        wrong.is_empty(),
        "{} of {} rows differ from FastAPI:\n{}",
        wrong.len(),
        ROWS.len(),
        wrong.join("\n")
    );
}

/// The two schema 422s the corpus recorded, byte for byte. The bootstrap case's corpus
/// response masks the echoed password as `@secret@` (its `content-length` of 199 counts
/// the real one), so the request sends the masked value and the answer equals the
/// recorded body exactly; its length is then 193, which FastAPI also gives for it.
#[tokio::test]
async fn schema_error_422_corpus_cases() {
    const CASES: [&str; 2] = [
        include_str!("../../../../../tests/contracts/v3/auth_keys_mint_missing_label_cookie.json"),
        include_str!("../../../../../tests/contracts/v3/auth_keys_bootstrap_missing_label.json"),
    ];
    for case in CASES {
        let case: Value = serde_json::from_str(case).expect("a corpus case");
        let name = case["name"].as_str().expect("a case name");
        let model = match case["request"]["path"].as_str() {
            Some("/api/auth/keys") => "mint",
            Some("/api/auth/keys/bootstrap") => "bootstrap",
            other => panic!("unexpected path {other:?}"),
        };
        let response = &case["response"];
        let echoed = &response["body"]["detail"][0]["input"];
        let (status, content, body) = answer(model, JSON, Body::from(compact(echoed))).await;
        assert_eq!(
            u64::from(status.as_u16()),
            response["status"].as_u64().expect("status"),
            "{name}"
        );
        assert_eq!(
            content.as_deref(),
            response["headers"]["content-type"].as_str(),
            "{name}"
        );
        assert_eq!(
            String::from_utf8_lossy(&body),
            String::from_utf8_lossy(&compact(&response["body"])),
            "{name}"
        );
        if model == "mint" {
            assert_eq!(
                body.len().to_string(),
                response["headers"]["content-length"]
                    .as_str()
                    .expect("content-length"),
                "{name}"
            );
        }
    }
}

/// pydantic's errors for the three models, in field order, and FastAPI's content-type
/// rule: without `application/json` or a `+json` subtype the body is not decoded, so the
/// raw text reaches the model and fails as `model_attributes_type`.
#[tokio::test]
async fn schema_error_422_shape() {
    const ROWS: &[Row] = &[
        ("mint", None, b"{\"label\":\"a\"}", 422, b"{\"detail\":[{\"type\":\"model_attributes_type\",\"loc\":[\"body\"],\"msg\":\"Input should be a valid dictionary or object to extract fields from\",\"input\":\"{\\\"label\\\":\\\"a\\\"}\"}]}"),
        ("mint", Some(""), b"{\"label\":\"a\"}", 422, b"{\"detail\":[{\"type\":\"model_attributes_type\",\"loc\":[\"body\"],\"msg\":\"Input should be a valid dictionary or object to extract fields from\",\"input\":\"{\\\"label\\\":\\\"a\\\"}\"}]}"),
        ("mint", Some("text/plain"), b"{\"label\":\"a\"}", 422, b"{\"detail\":[{\"type\":\"model_attributes_type\",\"loc\":[\"body\"],\"msg\":\"Input should be a valid dictionary or object to extract fields from\",\"input\":\"{\\\"label\\\":\\\"a\\\"}\"}]}"),
        ("mint", Some("application/jsonx"), b"{\"label\":\"a\"}", 422, b"{\"detail\":[{\"type\":\"model_attributes_type\",\"loc\":[\"body\"],\"msg\":\"Input should be a valid dictionary or object to extract fields from\",\"input\":\"{\\\"label\\\":\\\"a\\\"}\"}]}"),
        ("mint", Some("application"), b"{\"label\":\"a\"}", 422, b"{\"detail\":[{\"type\":\"model_attributes_type\",\"loc\":[\"body\"],\"msg\":\"Input should be a valid dictionary or object to extract fields from\",\"input\":\"{\\\"label\\\":\\\"a\\\"}\"}]}"),
        ("mint", Some("application/x-www-form-urlencoded"), b"{\"label\":\"a\"}", 422, b"{\"detail\":[{\"type\":\"model_attributes_type\",\"loc\":[\"body\"],\"msg\":\"Input should be a valid dictionary or object to extract fields from\",\"input\":\"{\\\"label\\\":\\\"a\\\"}\"}]}"),
        ("mint", Some("application/json"), b"", 422, b"{\"detail\":[{\"type\":\"missing\",\"loc\":[\"body\"],\"msg\":\"Field required\",\"input\":null}]}"),
        ("mint", Some("application/json"), b"null", 422, b"{\"detail\":[{\"type\":\"missing\",\"loc\":[\"body\"],\"msg\":\"Field required\",\"input\":null}]}"),
        ("mint", Some("application/json"), b"[]", 422, b"{\"detail\":[{\"type\":\"model_attributes_type\",\"loc\":[\"body\"],\"msg\":\"Input should be a valid dictionary or object to extract fields from\",\"input\":[]}]}"),
        ("mint", Some("application/json"), b"\"x\"", 422, b"{\"detail\":[{\"type\":\"model_attributes_type\",\"loc\":[\"body\"],\"msg\":\"Input should be a valid dictionary or object to extract fields from\",\"input\":\"x\"}]}"),
        ("mint", Some("application/json"), b"7", 422, b"{\"detail\":[{\"type\":\"model_attributes_type\",\"loc\":[\"body\"],\"msg\":\"Input should be a valid dictionary or object to extract fields from\",\"input\":7}]}"),
        ("mint", Some("application/json"), b"{}", 422, b"{\"detail\":[{\"type\":\"missing\",\"loc\":[\"body\",\"label\"],\"msg\":\"Field required\",\"input\":{}}]}"),
        ("mint", Some("application/json"), b"{\"label\":\"\"}", 422, b"{\"detail\":[{\"type\":\"string_too_short\",\"loc\":[\"body\",\"label\"],\"msg\":\"String should have at least 1 character\",\"input\":\"\",\"ctx\":{\"min_length\":1}}]}"),
        ("mint", Some("application/json"), b"{\"label\":5}", 422, b"{\"detail\":[{\"type\":\"string_type\",\"loc\":[\"body\",\"label\"],\"msg\":\"Input should be a valid string\",\"input\":5}]}"),
        ("mint", Some("application/json"), b"{\"label\":null}", 422, b"{\"detail\":[{\"type\":\"string_type\",\"loc\":[\"body\",\"label\"],\"msg\":\"Input should be a valid string\",\"input\":null}]}"),
        ("login", Some("application/json"), b"{\"email\":\"a@b\",\"password\":\"p\",\"remember_me\":2}", 422, b"{\"detail\":[{\"type\":\"bool_parsing\",\"loc\":[\"body\",\"remember_me\"],\"msg\":\"Input should be a valid boolean, unable to interpret input\",\"input\":2}]}"),
        ("login", Some("application/json"), b"{\"email\":\"a@b\",\"password\":\"p\",\"remember_me\":\"maybe\"}", 422, b"{\"detail\":[{\"type\":\"bool_parsing\",\"loc\":[\"body\",\"remember_me\"],\"msg\":\"Input should be a valid boolean, unable to interpret input\",\"input\":\"maybe\"}]}"),
        ("login", Some("application/json"), b"{\"email\":\"a@b\",\"password\":\"p\",\"remember_me\":null}", 422, b"{\"detail\":[{\"type\":\"bool_type\",\"loc\":[\"body\",\"remember_me\"],\"msg\":\"Input should be a valid boolean\",\"input\":null}]}"),
        ("login", Some("application/json"), b"{}", 422, b"{\"detail\":[{\"type\":\"missing\",\"loc\":[\"body\",\"email\"],\"msg\":\"Field required\",\"input\":{}},{\"type\":\"missing\",\"loc\":[\"body\",\"password\"],\"msg\":\"Field required\",\"input\":{}}]}"),
        ("login", Some("application/json"), b"{\"email\":1,\"password\":[\"p\"]}", 422, b"{\"detail\":[{\"type\":\"string_type\",\"loc\":[\"body\",\"email\"],\"msg\":\"Input should be a valid string\",\"input\":1},{\"type\":\"string_type\",\"loc\":[\"body\",\"password\"],\"msg\":\"Input should be a valid string\",\"input\":[\"p\"]}]}"),
        ("bootstrap", Some("application/json"), b"{\"email\":\"e\",\"password\":\"p\",\"label\":\"l\",\"machine_id\":\"nope\"}", 422, b"{\"detail\":[{\"type\":\"uuid_parsing\",\"loc\":[\"body\",\"machine_id\"],\"msg\":\"Input should be a valid UUID, invalid character: expected an optional prefix of `urn:uuid:` followed by [0-9a-fA-F-], found `n` at 1\",\"input\":\"nope\",\"ctx\":{\"error\":\"invalid character: expected an optional prefix of `urn:uuid:` followed by [0-9a-fA-F-], found `n` at 1\"}}]}"),
        ("bootstrap", Some("application/json"), b"{\"email\":\"e\",\"password\":\"p\",\"label\":\"l\",\"machine_id\":\"6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0b0\"}", 422, b"{\"detail\":[{\"type\":\"uuid_parsing\",\"loc\":[\"body\",\"machine_id\"],\"msg\":\"Input should be a valid UUID, invalid group length in group 4: expected 12, found 11\",\"input\":\"6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0b0\",\"ctx\":{\"error\":\"invalid group length in group 4: expected 12, found 11\"}}]}"),
        ("bootstrap", Some("application/json"), b"{\"email\":\"e\",\"password\":\"p\",\"label\":\"l\",\"machine_id\":7}", 422, b"{\"detail\":[{\"type\":\"uuid_type\",\"loc\":[\"body\",\"machine_id\"],\"msg\":\"UUID input should be a string, bytes or UUID object\",\"input\":7}]}"),
        ("bootstrap", Some("application/json"), b"{\"email\":\"e\",\"password\":\"p\",\"label\":\"l\",\"machine_id\":\"6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0b02\",\"hostname\":5}", 422, b"{\"detail\":[{\"type\":\"string_type\",\"loc\":[\"body\",\"hostname\"],\"msg\":\"Input should be a valid string\",\"input\":5}]}"),
        ("bootstrap", Some("application/json"), b"{}", 422, b"{\"detail\":[{\"type\":\"missing\",\"loc\":[\"body\",\"email\"],\"msg\":\"Field required\",\"input\":{}},{\"type\":\"missing\",\"loc\":[\"body\",\"password\"],\"msg\":\"Field required\",\"input\":{}},{\"type\":\"missing\",\"loc\":[\"body\",\"machine_id\"],\"msg\":\"Field required\",\"input\":{}},{\"type\":\"missing\",\"loc\":[\"body\",\"label\"],\"msg\":\"Field required\",\"input\":{}}]}"),
    ];
    let wrong = mismatches(ROWS).await;
    assert!(
        wrong.is_empty(),
        "{} of {} rows differ from FastAPI:\n{}",
        wrong.len(),
        ROWS.len(),
        wrong.join("\n")
    );
}

/// Bodies pydantic accepts: JSON content-type parameters and `+json` subtypes, extra and
/// repeated keys (the last wins), a UTF-8 BOM and UTF-16 text (`json.loads` detects the
/// encoding), lax booleans, and every UUID spelling `uuid.UUID` reads.
#[tokio::test]
async fn accepted_bodies_match_pydantic() {
    const ROWS: &[Row] = &[
        ("mint", Some("application/json; charset=utf-8"), b"{\"label\":\"a\"}", 200, b"{\"ok\":{\"label\":\"a\"}}"),
        ("mint", Some("APPLICATION/JSON"), b"{\"label\":\"a\"}", 200, b"{\"ok\":{\"label\":\"a\"}}"),
        ("mint", Some("application/vnd.api+json"), b"{\"label\":\"a\"}", 200, b"{\"ok\":{\"label\":\"a\"}}"),
        ("mint", Some("application/json"), b"{\"label\":\"a\",\"extra\":1}", 200, b"{\"ok\":{\"label\":\"a\"}}"),
        ("mint", Some("application/json"), b"{\"label\":\"x\",\"label\":\"y\"}", 200, b"{\"ok\":{\"label\":\"y\"}}"),
        ("mint", Some("application/json"), b"\xef\xbb\xbf{\"label\":\"a\"}", 200, b"{\"ok\":{\"label\":\"a\"}}"),
        ("mint", Some("application/json"), b"{\x00\"\x00l\x00a\x00b\x00e\x00l\x00\"\x00:\x00\"\x00a\x00\"\x00}\x00", 200, b"{\"ok\":{\"label\":\"a\"}}"),
        ("login", Some("application/json"), b"{\"email\":\"a@b\",\"password\":\"p\"}", 200, b"{\"ok\":{\"email\":\"a@b\",\"password\":\"p\",\"remember_me\":false}}"),
        ("login", Some("application/json"), b"{\"email\":\"a@b\",\"password\":\"p\",\"remember_me\":true}", 200, b"{\"ok\":{\"email\":\"a@b\",\"password\":\"p\",\"remember_me\":true}}"),
        ("login", Some("application/json"), b"{\"email\":\"a@b\",\"password\":\"p\",\"remember_me\":\"yes\"}", 200, b"{\"ok\":{\"email\":\"a@b\",\"password\":\"p\",\"remember_me\":true}}"),
        ("login", Some("application/json"), b"{\"email\":\"a@b\",\"password\":\"p\",\"remember_me\":\"Off\"}", 200, b"{\"ok\":{\"email\":\"a@b\",\"password\":\"p\",\"remember_me\":false}}"),
        ("login", Some("application/json"), b"{\"email\":\"a@b\",\"password\":\"p\",\"remember_me\":1}", 200, b"{\"ok\":{\"email\":\"a@b\",\"password\":\"p\",\"remember_me\":true}}"),
        ("login", Some("application/json"), b"{\"email\":\"a@b\",\"password\":\"p\",\"remember_me\":1.0}", 200, b"{\"ok\":{\"email\":\"a@b\",\"password\":\"p\",\"remember_me\":true}}"),
        ("bootstrap", Some("application/json"), b"{\"email\":\"e\",\"password\":\"p\",\"label\":\"l\",\"machine_id\":\"6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0b02\"}", 200, b"{\"ok\":{\"email\":\"e\",\"password\":\"p\",\"machine_id\":\"6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0b02\",\"hostname\":null,\"os\":null,\"label\":\"l\"}}"),
        ("bootstrap", Some("application/json"), b"{\"email\":\"e\",\"password\":\"p\",\"label\":\"l\",\"machine_id\":\"6F1D0B2A7C3E4A519B8D0A0A0A0A0B02\",\"hostname\":null,\"os\":\"darwin\"}", 200, b"{\"ok\":{\"email\":\"e\",\"password\":\"p\",\"machine_id\":\"6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0b02\",\"hostname\":null,\"os\":\"darwin\",\"label\":\"l\"}}"),
        ("bootstrap", Some("application/json"), b"{\"email\":\"e\",\"password\":\"p\",\"label\":\"l\",\"machine_id\":\"urn:uuid:6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0b02\"}", 200, b"{\"ok\":{\"email\":\"e\",\"password\":\"p\",\"machine_id\":\"6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0b02\",\"hostname\":null,\"os\":null,\"label\":\"l\"}}"),
    ];
    let wrong = mismatches(ROWS).await;
    assert!(
        wrong.is_empty(),
        "{} of {} rows differ from FastAPI:\n{}",
        wrong.len(),
        ROWS.len(),
        wrong.join("\n")
    );
}
