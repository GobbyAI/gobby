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
            json!({
                "email": req.email.as_str(),
                "password": req.password.as_str(),
                "remember_me": req.remember_me,
            })
        }),
        "mint" => read
            .validate::<MintKeyRequest>()
            .map(|req| json!({"label": req.label})),
        "bootstrap" => read.validate::<BootstrapKeyRequest>().map(|req| {
            json!({
                "email": req.email.as_str(),
                "password": req.password.as_str(),
                "machine_id": req.machine_id.to_string(),
                "hostname": req.hostname.as_ref().map(|text| text.as_str()),
                "os": req.os.as_ref().map(|text| text.as_str()),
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

/// The global handler's answer to an uncaught exception
/// (`src/gobby/servers/exception_handlers.py:123-145`), which is what Python sends when a
/// validation error's echoed input cannot be rendered.
const GLOBAL_500: &str =
    r#"{"status":"error","message":"Internal server error","error_logged":true}"#;

/// One JSON answer's status and body.
async fn json_reply(model: &str, body: String) -> (u16, String) {
    let (status, content, bytes) = answer(model, JSON, Body::from(body)).await;
    assert_eq!(content.as_deref(), JSON);
    (
        status.as_u16(),
        String::from_utf8(bytes).expect("a UTF-8 answer"),
    )
}

/// `levels` arrays, each the only item of the one around it.
fn nested(levels: usize) -> String {
    format!("{}{}", "[".repeat(levels), "]".repeat(levels))
}

/// CPython reads at most 4,300 decimal digits into an `int`
/// (`sys.get_int_max_str_digits()`), sign aside, and raises `ValueError` past that, which
/// FastAPI answers with its 400 (`fastapi/routing.py:445-449`) even for an ignored member. A
/// float has no such limit.
#[tokio::test]
async fn integer_digit_limit_400() {
    let (at, over) = ("1".repeat(4300), "1".repeat(4301));
    for sign in ["", "-"] {
        let ignored = |digits: &str| format!(r#"{{"label":"a","x":{sign}{digits}}}"#);
        assert_eq!(
            json_reply("mint", ignored(&at)).await,
            (200, r#"{"ok":{"label":"a"}}"#.to_owned()),
            "{sign:?} 4300 digits"
        );
        assert_eq!(
            json_reply("mint", ignored(&over)).await,
            (
                400,
                r#"{"detail":"There was an error parsing the body"}"#.to_owned()
            ),
            "{sign:?} 4301 digits"
        );
        assert_eq!(
            json_reply("mint", format!(r#"{{"label":{sign}{at}}}"#)).await,
            (
                422,
                format!(
                    r#"{{"detail":[{{"type":"string_type","loc":["body","label"],"msg":"Input should be a valid string","input":{sign}{at}}}]}}"#
                )
            ),
            "{sign:?} 4300 digits echoed"
        );
    }
    let long_float = format!(r#"{{"label":"a","x":{over}.5}}"#);
    assert_eq!(
        json_reply("mint", long_float).await,
        (200, r#"{"ok":{"label":"a"}}"#.to_owned())
    );
}

/// Python's 422 echoes the input through `json.dumps(..., allow_nan=False)` and a UTF-8
/// encode, so a non-finite float or a lone surrogate anywhere in it raises, and the global
/// handler answers 500 (`src/gobby/servers/exception_handlers.py:123-145`). So do bytes that
/// are not UTF-8 in a body FastAPI does not decode. The same values in an ignored member of a
/// valid body are accepted.
#[tokio::test]
async fn unrenderable_echo_500() {
    for value in [
        "NaN",
        "Infinity",
        "-Infinity",
        "1e999",
        r#"["\udc00"]"#,
        r#"{"\ud800":1}"#,
    ] {
        for body in [
            format!(r#"{{"label":{value}}}"#),
            format!(r#"{{"x":{value}}}"#),
            format!("[{value}]"),
        ] {
            assert_eq!(
                json_reply("mint", body.clone()).await,
                (500, GLOBAL_500.to_owned()),
                "{body}"
            );
        }
        let ignored = format!(r#"{{"label":"a","x":{value}}}"#);
        assert_eq!(
            json_reply("mint", ignored.clone()).await,
            (200, r#"{"ok":{"label":"a"}}"#.to_owned()),
            "{ignored}"
        );
    }
    const ROWS: &[Row] = &[
        (
            "mint",
            Some("text/plain"),
            b"{\"label\":\"\xff\"}",
            500,
            GLOBAL_500.as_bytes(),
        ),
        (
            "login",
            JSON,
            b"{\"email\":\"a@b\",\"password\":\"p\",\"remember_me\":NaN}",
            500,
            GLOBAL_500.as_bytes(),
        ),
        (
            "login",
            JSON,
            b"{\"email\":\"a@b\",\"password\":\"p\",\"remember_me\":\"\\ud800\"}",
            500,
            GLOBAL_500.as_bytes(),
        ),
    ];
    assert_eq!(mismatches(ROWS).await, Vec::<String>::new());
}

/// pydantic's lax bool reads a number that is exactly a machine integer as that integer: 0
/// and 1 are booleans and any other is `bool_parsing`. A fraction, an integer past `i64` and
/// a float of 2^63 or more in size, either sign, are `bool_type`.
#[tokio::test]
async fn lax_boolean_numbers() {
    for (number, read) in [
        ("1.0", true),
        ("1e0", true),
        ("0.0", false),
        ("-0.0", false),
        ("-0", false),
    ] {
        let body = format!(r#"{{"email":"a@b","password":"p","remember_me":{number}}}"#);
        assert_eq!(
            json_reply("login", body).await,
            (
                200,
                format!(r#"{{"ok":{{"email":"a@b","password":"p","remember_me":{read}}}}}"#)
            ),
            "{number}"
        );
    }
    const PARSING: (&str, &str) = (
        "bool_parsing",
        "Input should be a valid boolean, unable to interpret input",
    );
    const TYPE: (&str, &str) = ("bool_type", "Input should be a valid boolean");
    for (number, (kind, msg), echoed) in [
        ("2.0", PARSING, "2.0"),
        ("-1.0", PARSING, "-1.0"),
        ("1e18", PARSING, "1e+18"),
        ("9223372036854775807", PARSING, "9223372036854775807"),
        ("-9223372036854775808", PARSING, "-9223372036854775808"),
        ("-9223372036854774784.0", PARSING, "-9.223372036854775e+18"),
        ("-9223372036854775808.0", TYPE, "-9.223372036854776e+18"),
        ("9223372036854775808.0", TYPE, "9.223372036854776e+18"),
        ("9223372036854775808", TYPE, "9223372036854775808"),
        ("0.5", TYPE, "0.5"),
        ("1e300", TYPE, "1e+300"),
    ] {
        let body = format!(r#"{{"email":"a@b","password":"p","remember_me":{number}}}"#);
        assert_eq!(
            json_reply("login", body).await,
            (
                422,
                format!(
                    r#"{{"detail":[{{"type":"{kind}","loc":["body","remember_me"],"msg":"{msg}","input":{echoed}}}]}}"#
                )
            ),
            "{number}"
        );
    }
}

/// The UUID error texts of the `uuid` release pydantic-core links. Positions count from 1 in
/// the whole text, except that a braced or URN text of a full UUID's length is reported
/// without its wrapping.
#[tokio::test]
async fn uuid_error_texts() {
    const HEX: &str = "invalid character: expected an optional prefix of `urn:uuid:` followed by [0-9a-fA-F-], found ";
    for (text, prefix, error) in [
        (
            "",
            "",
            "invalid length: expected length 32 for simple format, found 0",
        ),
        (
            "6f1d0b2a7c3e4a519b8d0a0a0a0a0b0",
            "",
            "invalid length: expected length 32 for simple format, found 31",
        ),
        ("6f1d0b2a7c3e4a519b8d0a0a0a0a0b0g", HEX, "`g` at 32"),
        (
            "6f1d0b2a-7c3e4a519b8d0a0a0a0a0b02",
            "",
            "invalid group count: expected 5, found 2",
        ),
        (
            "6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0b02-00",
            "",
            "invalid group count: expected 5, found 6",
        ),
        (
            "6f1d0b2-a7c3e-4a51-9b8d-0a0a0a0a0b02",
            "",
            "invalid group length in group 0: expected 8, found 7",
        ),
        (
            "6f1d0b2a-7c3-e4a51-9b8d-0a0a0a0a0b02",
            "",
            "invalid group length in group 1: expected 4, found 3",
        ),
        (
            "----",
            "",
            "invalid group length in group 0: expected 8, found 0",
        ),
        (" 6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0b02", HEX, "` ` at 1"),
        (
            "6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0b0\u{e9}",
            HEX,
            "`\u{e9}` at 36",
        ),
        (
            "URN:UUID:6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0b02",
            HEX,
            "`U` at 1",
        ),
        ("{6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0b02", HEX, "`{` at 1"),
        ("{}", "", "invalid group count: expected 5, found 1"),
        ("{g}", HEX, "`g` at 2"),
        (
            "{6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0b0}",
            "",
            "invalid group length in group 4: expected 12, found 13",
        ),
        ("{6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0b0g}", HEX, "`g` at 36"),
        (
            "{6f1d0b2a-7c3e-4a51-9b8-d0a0a0a0a0b02}",
            "",
            "invalid group length in group 3: expected 4, found 3",
        ),
        (
            "{aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa}",
            "",
            "invalid length: expected length 32 for simple format, found 36",
        ),
        ("urn:uuid:g", HEX, "`g` at 10"),
        (
            "urn:uuid:6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0b0g",
            HEX,
            "`g` at 36",
        ),
        (
            "urn:uuid:6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0b0",
            "",
            "invalid group length in group 4: expected 12, found 20",
        ),
    ] {
        let body = format!(r#"{{"email":"e","password":"p","label":"l","machine_id":"{text}"}}"#);
        assert_eq!(
            json_reply("bootstrap", body).await,
            (
                422,
                format!(
                    r#"{{"detail":[{{"type":"uuid_parsing","loc":["body","machine_id"],"msg":"Input should be a valid UUID, {prefix}{error}","input":"{text}","ctx":{{"error":"{prefix}{error}"}}}}]}}"#
                )
            ),
            "{text:?}"
        );
    }
}

/// A validation error echoes its input, and Python's `jsonable_encoder` recurses over the
/// echo, so a deep enough one raises `RecursionError` and the global handler answers 500
/// (`src/gobby/servers/exception_handlers.py:123-145`). Natively that is an echo reaching more
/// than 1,000 containers deep in the body, Python's `sys.getrecursionlimit()`. Python gives
/// the same answers at 970 and 1,001. In between, its answer depends on its stack; it
/// answered 500 to all three shapes at 1,000. An error that echoes only a shallow member is a
/// 422 whatever an ignored member holds.
#[tokio::test]
async fn deep_echo_500_past_recursion_limit() {
    for (depth, status) in [(970, 422), (1000, 422), (1001, 500)] {
        let member = nested(depth - 1);
        let missing = format!(r#"{{"password":"p","x":{member}}}"#);
        let wrong_type = format!(r#"{{"email":{member},"password":"p"}}"#);
        let list = nested(depth);
        for (body, kind, loc, msg, echoed) in [
            (
                &missing,
                "missing",
                r#""body","email""#,
                "Field required",
                &missing,
            ),
            (
                &wrong_type,
                "string_type",
                r#""body","email""#,
                "Input should be a valid string",
                &member,
            ),
            (
                &list,
                "model_attributes_type",
                r#""body""#,
                "Input should be a valid dictionary or object to extract fields from",
                &list,
            ),
        ] {
            let want = if status == 422 {
                format!(
                    r#"{{"detail":[{{"type":"{kind}","loc":[{loc}],"msg":"{msg}","input":{echoed}}}]}}"#
                )
            } else {
                GLOBAL_500.to_owned()
            };
            assert_eq!(
                json_reply("login", body.clone()).await,
                (status, want),
                "{kind} at depth {depth}"
            );
        }
    }
    let shallow = format!(r#"{{"email":1,"password":"p","x":{}}}"#, nested(1100));
    assert_eq!(
        json_reply("login", shallow).await,
        (
            422,
            r#"{"detail":[{"type":"string_type","loc":["body","email"],"msg":"Input should be a valid string","input":1}]}"#.to_owned()
        )
    );
}

/// Nesting in an ignored member is no error: Python accepts 1,100 levels, and the body limit
/// is the only bound here. The deepest bodies that fit are read, answered and dropped on an
/// ordinary test thread's stack, whether accepted, refused by the model or cut off.
#[tokio::test]
async fn deep_ignored_member_accepted() {
    const ACCEPTED: &str = r#"{"ok":{"email":"a@b","password":"p","remember_me":false}}"#;
    let with_member = |member: &str| format!(r#"{{"email":"a@b","password":"p","x":{member}}}"#);
    let arrays = nested((AUTH_JSON_BODY_LIMIT - 64) / 2);
    let levels = (AUTH_JSON_BODY_LIMIT - 64) / 5;
    let objects = format!("{}1{}", r#"{"":"#.repeat(levels), "}".repeat(levels));
    for (shape, member) in [
        ("1,100 arrays", &nested(1100)),
        ("the deepest arrays", &arrays),
        ("the deepest objects", &objects),
    ] {
        assert_eq!(
            json_reply("login", with_member(member)).await,
            (200, ACCEPTED.to_owned()),
            "{shape}"
        );
    }

    let list = nested(AUTH_JSON_BODY_LIMIT / 2);
    assert_eq!(list.len(), AUTH_JSON_BODY_LIMIT);
    assert_eq!(
        json_reply("login", list).await,
        (500, GLOBAL_500.to_owned()),
        "a top-level list"
    );
    assert_eq!(
        json_reply("login", "[".repeat(AUTH_JSON_BODY_LIMIT)).await,
        (
            422,
            format!(
                r#"{{"detail":[{{"type":"json_invalid","loc":["body",{AUTH_JSON_BODY_LIMIT}],"msg":"JSON decode error","input":{{}},"ctx":{{"error":"Expecting value"}}}}]}}"#
            )
        ),
        "a cut-off list"
    );
}

/// pydantic keeps a lone surrogate in a plain `str` field, so the models accept one in
/// `email`, `password`, `hostname` and `os`, and the handler runs. Such a string has no UTF-8
/// text, which these rows show as `null`. A field with `min_length` is read as text during
/// validation and fails there, and the error's echo of it cannot be rendered.
#[tokio::test]
async fn lone_surrogate_accepted_in_plain_strings() {
    const ROWS: &[Row] = &[
        ("login", JSON, b"{\"email\":\"a\\ud800@b\",\"password\":\"p\"}", 200, b"{\"ok\":{\"email\":null,\"password\":\"p\",\"remember_me\":false}}"),
        ("login", JSON, b"{\"email\":\"a@b\",\"password\":\"\\udfff\"}", 200, b"{\"ok\":{\"email\":\"a@b\",\"password\":null,\"remember_me\":false}}"),
        ("login", JSON, b"{\"email\":\"a@b\",\"password\":\"\\ud83d\\ude00\"}", 200, b"{\"ok\":{\"email\":\"a@b\",\"password\":\"\xf0\x9f\x98\x80\",\"remember_me\":false}}"),
        ("bootstrap", JSON, b"{\"email\":\"e\",\"password\":\"p\",\"label\":\"l\",\"machine_id\":\"6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0b02\",\"hostname\":\"h\\ud800\",\"os\":\"\\udc00\"}", 200, b"{\"ok\":{\"email\":\"e\",\"password\":\"p\",\"machine_id\":\"6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0b02\",\"hostname\":null,\"os\":null,\"label\":\"l\"}}"),
        ("bootstrap", JSON, b"{\"email\":\"e\",\"password\":\"p\",\"label\":\"\\ud800\",\"machine_id\":\"6f1d0b2a-7c3e-4a51-9b8d-0a0a0a0a0b02\"}", 500, GLOBAL_500.as_bytes()),
        ("mint", JSON, b"{\"label\":\"a\\ud800\"}", 500, GLOBAL_500.as_bytes()),
    ];
    assert_eq!(mismatches(ROWS).await, Vec::<String>::new());
}
