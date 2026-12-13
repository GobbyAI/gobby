use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use http_body_util::BodyExt;
use serde_json::json;

use super::{
    declares_json, list_page, opens_with_frontmatter, override_id, parse_int, parse_save,
    percent_decode, python_strip, refuse_unread_body,
};

/// FastAPI reads the body as JSON only for these content types; any other body reaches
/// the request model as bytes, a 422 whose render fails on bytes that are not UTF-8.
/// Each answer is FastAPI's on Python 3.14: 200 where the body is read, 422 or the
/// global 500 where it is not.
#[test]
fn only_json_content_types_read_the_body() {
    let read = |content_type: Option<&[u8]>, body: &[u8]| {
        let mut headers = HeaderMap::new();
        if let Some(value) = content_type {
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_bytes(value).expect("a valid header value"),
            );
        }
        if declares_json(&headers) {
            "read".to_owned()
        } else {
            format!("{:?}", refuse_unread_body(body))
        }
    };
    /// A label, the content type sent, the body and FastAPI's answer.
    type Case<'a> = (&'a str, Option<&'a [u8]>, &'a [u8], &'a str);
    let json_body = br#"{"content":"Body"}"#;
    let cases: [Case<'_>; 10] = [
        ("no content-type", None, json_body, "Invalid"),
        ("text/plain", Some(b"text/plain"), json_body, "Invalid"),
        (
            "application/merge-patch+json",
            Some(b"application/merge-patch+json"),
            json_body,
            "read",
        ),
        (
            "upper case with parameter",
            Some(b"  APPLICATION/JSON ; charset=utf-8"),
            json_body,
            "read",
        ),
        (
            "two slashes",
            Some(b"application/json/x"),
            json_body,
            "Invalid",
        ),
        (
            "application/vnd.x+json",
            Some(b"application/vnd.x+json"),
            json_body,
            "read",
        ),
        ("text/json", Some(b"text/json"), json_body, "Invalid"),
        (
            "text/plain, invalid utf-8",
            Some(b"text/plain"),
            b"{\"content\":\"\xff\"}",
            "Unrenderable",
        ),
        ("text/plain, empty", Some(b"text/plain"), b"", "Invalid"),
        (
            "text/plain, NaN",
            Some(b"text/plain"),
            br#"{"content":NaN}"#,
            "Invalid",
        ),
    ];
    let answers: Vec<(&str, String)> = cases
        .iter()
        .map(|(label, content_type, body, _)| (*label, read(*content_type, body)))
        .collect();
    let expected: Vec<(&str, String)> = cases
        .iter()
        .map(|(label, _, _, answer)| (*label, (*answer).to_owned()))
        .collect();
    assert_eq!(answers, expected);
}

#[test]
fn override_ids_match_python_uuid5() {
    assert_eq!(
        override_id("area/fresh", "global", None).to_string(),
        "3e81fa4f-1f25-5b2f-8d43-3df6e1a39ae0"
    );
    assert_eq!(
        override_id(
            "é/x",
            "project",
            Some(&"0b1c2d3e-0000-4000-8000-000000000001".to_owned())
        )
        .to_string(),
        "c4e804c4-2777-5977-84b9-d95cf08a1ab4"
    );
}

#[test]
fn frontmatter_needs_raw_opening_and_a_closing_line() {
    assert!(opens_with_frontmatter("---\na: 1\n---\nBody"));
    assert!(opens_with_frontmatter("--- \t\na: 1\n \u{1c}---\r\nBody"));
    assert!(!opens_with_frontmatter(" ---\na: 1\n---\nBody"));
    assert!(!opens_with_frontmatter("---\na: 1\nBody"));
    assert!(!opens_with_frontmatter("---"));
    assert!(!opens_with_frontmatter("----\n---\n"));
    assert_eq!(python_strip("\u{1f} body \u{a0}\n"), "body");
}

#[test]
fn list_integers_follow_pydantic_lax_parsing() {
    let parsed: Vec<Option<i128>> = [
        "5", " 5 ", "+5", "-1", "05", "1_000", "5.0", "5.00", "1_0.0", "\u{a0}5", "5.", "5.5",
        "_5", "5_", "1__0", "", "+", "0x10", "1e3", "\u{ff15}", "5\u{1c}",
    ]
    .into_iter()
    .map(parse_int)
    .collect();
    assert_eq!(
        json!(parsed),
        json!([
            5, 5, 5, -1, 5, 1000, 5, 5, 10, 5, null, null, null, null, null, null, null, null,
            null, null, null
        ])
    );
    assert_eq!(
        parse_int("99999999999999999999999999999999999999999"),
        Some(i128::MAX)
    );
}

#[tokio::test]
async fn list_query_refusals_are_fastapi_lists() {
    assert_eq!(
        list_page(Some("limit=0&limit=3&offset=1_0")).ok(),
        Some((3, 10))
    );
    assert_eq!(list_page(None).ok(), Some((500, 0)));
    let Err(refusal) = list_page(Some("limit=1&limit=0&offset=x")) else {
        panic!("limit 0 and offset x are refused");
    };
    assert_eq!(refusal.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = refusal
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).expect("json"),
        json!({"detail": [
            {
                "type": "greater_than_equal",
                "loc": ["query", "limit"],
                "msg": "Input should be greater than or equal to 1",
                "input": "0",
                "ctx": {"ge": 1},
            },
            {
                "type": "int_parsing",
                "loc": ["query", "offset"],
                "msg": "Input should be a valid integer, unable to parse string as an integer",
                "input": "x",
            },
        ]})
    );
}

/// What a save reads from a body, or why it refuses it, as one line: the content's
/// length in code points and whether it holds a lone surrogate.
fn read_save(body: &[u8]) -> String {
    match parse_save(body).and_then(|request| request.members().map(|_| request)) {
        Ok(request) => format!(
            "read {} unencodable={}",
            request.content.chars().count(),
            request.unencodable
        ),
        Err(refusal) => format!("{refusal:?}"),
    }
}

/// Each body's answer is FastAPI's on Python 3.14 with the real request model and
/// exception handlers: a read body is Python's 200 (its route then fails storing a
/// lone surrogate in `content`), `Unreadable` its 400, `Invalid` its 422 and
/// `Unrenderable` its global 500, where the 422 cannot render the refused input. The last
/// four bodies refuse members only the native contract reads.
#[test]
fn save_bodies_read_as_fastapi_reads_them() {
    let digits = |count: usize| format!("1{}", "0".repeat(count - 1));
    let utf16_le =
        |text: &str| -> Vec<u8> { text.encode_utf16().flat_map(u16::to_le_bytes).collect() };
    let utf32 = |text: &str, big_endian: bool| -> Vec<u8> {
        text.chars()
            .flat_map(|c| {
                let point = u32::from(c);
                if big_endian {
                    point.to_be_bytes()
                } else {
                    point.to_le_bytes()
                }
            })
            .collect()
    };
    let plain = r#"{"content":"Body"}"#;
    let mut utf16_bom = b"\xff\xfe".to_vec();
    utf16_bom.extend(utf16_le(plain));
    let mut utf32_bom = b"\xff\xfe\x00\x00".to_vec();
    utf32_bom.extend(utf32(plain, false));
    let mut utf16_odd = utf16_le(plain);
    utf16_odd.push(b'x');
    let mut utf16_surrogate = utf16_le(r#"{"content":"B"#);
    utf16_surrogate.extend([0x00, 0xd8]);
    utf16_surrogate.extend(utf16_le(r#""}"#));
    let mut deep = br#"{"content":"Body","x":"#.to_vec();
    deep.extend(
        "[".repeat(100_000)
            .bytes()
            .chain("]".repeat(100_000).bytes()),
    );
    deep.push(b'}');
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        (
            "4300-digit integer",
            format!(r#"{{"content":"Body","n":{}}}"#, digits(4300)).into_bytes(),
            "read 4 unencodable=false",
        ),
        (
            "4301-digit integer",
            format!(r#"{{"content":"Body","n":{}}}"#, digits(4301)).into_bytes(),
            "Unreadable",
        ),
        (
            "4301-digit integer in variables",
            format!(
                r#"{{"content":"Body","variables":{{"v":{}}}}}"#,
                digits(4301)
            )
            .into_bytes(),
            "Unreadable",
        ),
        (
            "Infinity member",
            br#"{"content":"Body","x":Infinity}"#.to_vec(),
            "read 4 unencodable=false",
        ),
        (
            "-Infinity member",
            br#"{"content":"Body","x":-Infinity}"#.to_vec(),
            "read 4 unencodable=false",
        ),
        (
            "1e999 member",
            br#"{"content":"Body","x":1e999}"#.to_vec(),
            "read 4 unencodable=false",
        ),
        (
            "lone surrogate member",
            br#"{"content":"Body","x":"\ud800"}"#.to_vec(),
            "read 4 unencodable=false",
        ),
        (
            "lone surrogate in content",
            br#"{"content":"Body\ud800"}"#.to_vec(),
            "read 5 unencodable=true",
        ),
        (
            "NaN content",
            br#"{"content":NaN}"#.to_vec(),
            "Unrenderable",
        ),
        (
            "invalid UTF-8",
            b"{\"content\":\"\xff\"}".to_vec(),
            "Unreadable",
        ),
        (
            "UTF-8 BOM",
            b"\xef\xbb\xbf{\"content\":\"Body\"}".to_vec(),
            "read 4 unencodable=false",
        ),
        ("UTF-16-LE", utf16_le(plain), "read 4 unencodable=false"),
        ("100,000 levels deep", deep, "read 4 unencodable=false"),
        ("not JSON", br#"{"content":"#.to_vec(), "Invalid"),
        (
            "no content, NaN elsewhere",
            br#"{"variables":{"v":NaN}}"#.to_vec(),
            "Unrenderable",
        ),
        (
            "no content, lone surrogate elsewhere",
            br#"{"x":"\ud800"}"#.to_vec(),
            "Unrenderable",
        ),
        ("no content, finite", br#"{"x":1.5}"#.to_vec(), "Invalid"),
        ("top-level NaN", b"NaN".to_vec(), "Unrenderable"),
        (
            "array with Infinity",
            b"[Infinity]".to_vec(),
            "Unrenderable",
        ),
        ("array", b"[1]".to_vec(), "Invalid"),
        (
            "content 1e999",
            br#"{"content":1e999}"#.to_vec(),
            "Unrenderable",
        ),
        (
            "content list with lone surrogate",
            br#"{"content":["\ud800"]}"#.to_vec(),
            "Unrenderable",
        ),
        ("content list", br#"{"content":[1]}"#.to_vec(), "Invalid"),
        (
            "lone surrogate key, no content",
            br#"{"\ud800":1}"#.to_vec(),
            "Unrenderable",
        ),
        ("UTF-16 BOM", utf16_bom, "read 4 unencodable=false"),
        (
            "UTF-16-BE",
            plain.encode_utf16().flat_map(u16::to_be_bytes).collect(),
            "read 4 unencodable=false",
        ),
        ("UTF-32 BOM", utf32_bom, "read 4 unencodable=false"),
        ("UTF-32-LE", utf32(plain, false), "read 4 unencodable=false"),
        ("UTF-32-BE", utf32(plain, true), "read 4 unencodable=false"),
        ("UTF-16-LE odd length", utf16_odd, "Unreadable"),
        (
            "surrogate bytes in a member",
            b"{\"content\":\"Body\",\"x\":\"\xed\xa0\x80\"}".to_vec(),
            "read 4 unencodable=false",
        ),
        (
            "surrogate bytes in content",
            b"{\"content\":\"Body\xed\xa0\x80\"}".to_vec(),
            "read 5 unencodable=true",
        ),
        (
            "surrogate bytes outside a string",
            b"{\"content\":\"Body\"}\xed\xa0\x80".to_vec(),
            "Invalid",
        ),
        (
            "UTF-8 BOM then invalid UTF-8",
            b"\xef\xbb\xbf{\"content\":\"\xff\"}".to_vec(),
            "Unreadable",
        ),
        (
            "UTF-16-LE lone surrogate in content",
            utf16_surrogate,
            "read 2 unencodable=true",
        ),
        ("two bytes, NUL first", b"\x001".to_vec(), "Invalid"),
        (
            "UTF-32-LE past U+10FFFF",
            b"{\x00\x00\x00}\x00\x00\x00\x00\x00\x11\x00".to_vec(),
            "Unreadable",
        ),
        (
            "UTF-16-LE ending in a high surrogate",
            b"1\x00\x00\xd8".to_vec(),
            "Invalid",
        ),
        (
            "content escaped surrogate pair",
            br#"{"content":"\ud83d\ude00"}"#.to_vec(),
            "read 1 unencodable=false",
        ),
        (
            "content escaped high then escaped non-low",
            br#"{"content":"\ud83d\u0041"}"#.to_vec(),
            "read 2 unencodable=true",
        ),
        (
            "content raw surrogate pair bytes",
            b"{\"content\":\"\xed\xa0\xbd\xed\xb8\x80\"}".to_vec(),
            "read 2 unencodable=true",
        ),
        ("empty body", Vec::new(), "Invalid"),
        (
            "variables not an object",
            br#"{"content":"x","variables":[]}"#.to_vec(),
            "Invalid",
        ),
        (
            "version not a string",
            br#"{"content":"x","version":2}"#.to_vec(),
            "Invalid",
        ),
        (
            "NaN as variables",
            br#"{"content":"x","variables":NaN}"#.to_vec(),
            "Invalid",
        ),
        (
            "1e999 as description",
            br#"{"content":"x","description":1e999}"#.to_vec(),
            "Invalid",
        ),
    ];
    let answers: Vec<(&str, String)> = cases
        .iter()
        .map(|(label, body, _)| (*label, read_save(body)))
        .collect();
    let expected: Vec<(&str, String)> = cases
        .iter()
        .map(|(label, _, answer)| (*label, (*answer).to_owned()))
        .collect();
    assert_eq!(answers, expected);
}

/// The save stores `variables`, `description` and `version` from the body, so one that
/// holds a non-finite number, a lone surrogate or U+0000, which PostgreSQL refuses, makes
/// the body an invalid one. Python's save does not read these members.
#[test]
fn save_bodies_refuse_members_postgres_cannot_store() {
    let bodies: [&[u8]; 14] = [
        br#"{"content":"Body","variables":{"v":NaN}}"#,
        br#"{"content":"Body","variables":{"v":{"default":[Infinity]}}}"#,
        br#"{"content":"Body","variables":{"v":[{"a":-Infinity}]}}"#,
        br#"{"content":"Body","variables":{"v":1e999}}"#,
        br#"{"content":"Body","variables":{"v":"\ud800"}}"#,
        b"{\"content\":\"Body\",\"variables\":{\"v\":\"\xed\xa0\x80\"}}",
        br#"{"content":"Body","variables":{"v":"\u0000"}}"#,
        br#"{"content":"Body","variables":{"\ud800":1}}"#,
        br#"{"content":"Body","variables":{"v":{"a\u0000":1}}}"#,
        br#"{"content":"Body","description":"\ud800"}"#,
        br#"{"content":"Body","description":"\u0000"}"#,
        br#"{"content":"Body","version":"\ud800"}"#,
        b"{\"content\":\"Body\",\"version\":\"\xed\xa0\x80\"}",
        br#"{"content":"Body","version":"\u0000"}"#,
    ];
    let differences: Vec<String> = bodies
        .iter()
        .map(|body| (String::from_utf8_lossy(body), read_save(body)))
        .filter(|(_, answer)| answer != "Invalid")
        .map(|(body, answer)| format!("{body}: {answer}"))
        .collect();
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

/// A save body keeps integers of any width and nesting of any depth, and stores
/// Python's `json.dumps` of its variables.
#[test]
fn save_bodies_keep_wide_integers_and_deep_nesting() {
    let wide = "123456789012345678901234567890";
    let deep = format!("{}{}", "[".repeat(1000), "]".repeat(1000));
    let body = format!(
        r#"{{"content":"Body","version":"2","variables":{{"v":{{"default":[{wide},{deep}]}}}}}}"#
    );
    let request = parse_save(body.as_bytes()).ok();
    let saved = request.and_then(|request| {
        let members = request.members().ok()?;
        let variables = members.variables.as_ref().and_then(Option::as_ref);
        let stored = crate::prompt_variables::stored(variables).ok().flatten();
        Some((
            request.content,
            members.description,
            members.version,
            stored,
        ))
    });
    assert_eq!(
        saved,
        Some((
            "Body".to_owned(),
            None,
            Some("2".to_owned()),
            Some(format!(r#"{{"v": {{"default": [{wide}, {deep}]}}}}"#))
        ))
    );
    let cleared = parse_save(br#"{"content":"x","variables":null}"#).ok();
    let cleared = cleared.and_then(|request| request.members().ok());
    assert!(cleared.is_some_and(|members| matches!(members.variables, Some(None))));
}

#[test]
fn paths_decode_percent_escapes_only() {
    assert_eq!(percent_decode("area%2Fx%20y+z"), "area/x y+z");
    assert_eq!(percent_decode("bad%zz%2"), "bad%zz%2");
    assert_eq!(percent_decode("%C3%A9%FF"), "é\u{fffd}");
    // Python's `unquote` needs two hex digits; a sign is not one.
    assert_eq!(percent_decode("a%+1x%-fy%+F"), "a%+1x%-fy%+F");
}
