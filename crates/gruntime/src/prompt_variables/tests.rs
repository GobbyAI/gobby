use super::{
    BodyRefusal, DigitLimit, Member, PyJson, decode, detail_member, loads, loads_body, stored,
};

/// `json.dumps(value)` of a parsed value, whatever its truth value.
fn dumped(value: &PyJson) -> String {
    let mut out = String::new();
    super::write(value, value.root, super::Style::Python, &mut out).expect("json.dumps writes");
    out
}

fn shape(text: &str) -> String {
    shape_bytes(text.as_bytes())
}

fn shape_bytes(text: &[u8]) -> String {
    match loads(text) {
        Ok(value) => dumped(&value),
        Err(_) => "refused".to_owned(),
    }
}

fn nested_arrays(depth: usize) -> String {
    format!("{}{}", "[".repeat(depth), "]".repeat(depth))
}

fn nested_objects(depth: usize) -> String {
    format!("{}{{}}{}", r#"{"a": "#.repeat(depth), "}".repeat(depth))
}

/// Each answer is `json.dumps(json.loads(text))` on Python 3.14: what it accepts and
/// how it reads it, and what it refuses.
#[test]
fn loads_accepts_what_python_accepts() {
    let cases = [
        (" NaN ", "NaN"),
        ("-Infinity", "-Infinity"),
        ("1.0e400", "Infinity"),
        ("1e-400", "0.0"),
        ("-0", "0"),
        ("-0.0", "-0.0"),
        ("[NaN]", "[NaN]"),
        (r#""\ud800""#, r#""\ud800""#),
        // An escaped pair, a raw astral character and a low surrogate left alone.
        (
            "\"\\ud83d\\ude00\u{1f600}\\udc00\u{e9}\"",
            r#""\ud83d\ude00\ud83d\ude00\udc00\u00e9""#,
        ),
        (r#"{"a": 1, "b": 2, "a": 3}"#, r#"{"a": 3, "b": 2}"#),
        (
            "123456789012345678901234567890",
            "123456789012345678901234567890",
        ),
        (
            "[1.5, 1e20, 100.0, 1e16, 0.0001, 1e-05]",
            "[1.5, 1e+20, 100.0, 1e+16, 0.0001, 1e-05]",
        ),
        (
            r#""\u0000\u001f\u007f\"\\/\b\f\n\r\t""#,
            r#""\u0000\u001f\u007f\"\\/\b\f\n\r\t""#,
        ),
        ("nan", "refused"),
        ("-NaN", "refused"),
        ("+1", "refused"),
        ("01", "refused"),
        ("1.", "refused"),
        ("1e", "refused"),
        ("Infinityx", "refused"),
        ("[1,]", "refused"),
        (r#"{"a": 1,}"#, "refused"),
        ("\u{feff}{}", "refused"),
        ("\"\u{1}\"", "refused"),
        (r#""\x""#, "refused"),
        (r#""\u12g4""#, "refused"),
        ("\"open", "refused"),
        ("\u{a0}1", "refused"),
    ];
    let answers: Vec<_> = cases.iter().map(|(text, _)| (*text, shape(text))).collect();
    let expected: Vec<_> = cases
        .iter()
        .map(|(text, answer)| (*text, (*answer).to_owned()))
        .collect();
    assert_eq!(answers, expected);
}

/// A string is Python's code points: only a high surrogate escape directly followed by
/// a low one joins, while the three-byte form of a surrogate stays alone even beside
/// another, and objects sort by code point. Each answer is `json.dumps` of
/// `json.loads` of the bytes on Python 3.14.
#[test]
fn strings_hold_python_code_points() {
    let cases: [(&[u8], &str); 4] = [
        (b"\"\xed\xa0\xbd\xed\xb8\x80\"", r#""\ud83d\ude00""#),
        (br#""\ud83d\u0041""#, r#""\ud83dA""#),
        (b"\"\\ud83d\\ude00\xed\xa0\x80\"", r#""\ud83d\ude00\ud800""#),
        (
            b"[\"\\udc00\\ud800\", \"\xf0\x9f\x98\x80\"]",
            r#"["\udc00\ud800", "\ud83d\ude00"]"#,
        ),
    ];
    let answers: Vec<String> = cases.iter().map(|(text, _)| shape_bytes(text)).collect();
    let expected: Vec<String> = cases
        .iter()
        .map(|(_, answer)| (*answer).to_owned())
        .collect();
    assert_eq!(answers, expected);
    let sorted = decode(Some(r#"{"\ud83d\ude00": 1, "\uffff": 2, "a": 3}"#))
        .ok()
        .flatten()
        .map(|value| dumped(&value));
    assert_eq!(
        sorted.as_deref(),
        Some(r#"{"a": 3, "\uffff": 2, "\ud83d\ude00": 1}"#)
    );
    // The surrogate pair a member holds is one character; a lone surrogate is not text.
    let body = loads_body(br#"{"pair": "\ud83d\ude00", "lone": "a\ud800"}"#);
    let members = body.map(|body| (body.member("pair"), body.member("lone")));
    assert!(matches!(
        members,
        Ok((Member::Text(pair), Member::UnencodableText(lone)))
            if pair == "\u{1f600}" && lone == "a\u{fffd}"
    ));
}

#[test]
fn integers_stop_at_python_digit_limit() {
    let at_limit = format!("-1{}", "0".repeat(4299));
    assert_eq!(shape(&at_limit), at_limit);
    let past = format!("[1{}]", "0".repeat(4300));
    assert!(loads(past.as_bytes()).is_err_and(|error| error.is::<DigitLimit>()));
    // A request body past the limit is one FastAPI cannot read, not malformed JSON.
    assert!(matches!(
        loads_body(past.as_bytes()),
        Err(BodyRefusal::Unreadable)
    ));
    assert!(matches!(loads_body(b"[1,]"), Err(BodyRefusal::Malformed)));
    // A float literal has no digit limit.
    let long_float = format!("1{}.0", "0".repeat(5000));
    assert_eq!(shape(&long_float), "Infinity");
}

/// Values nested as deep as the save route's 2 MiB body allows read, sort, render,
/// check, store and drop on a thread with a 256 KiB stack.
#[test]
fn nesting_has_no_depth_limit() -> std::thread::Result<()> {
    std::thread::Builder::new()
        .stack_size(256 << 10)
        .spawn(|| {
            let arrays = nested_arrays(1_000_000);
            let deep = decode(Some(&arrays)).ok().flatten();
            assert_eq!(stored(deep.as_ref()).ok().flatten().as_ref(), Some(&arrays));
            assert!(detail_member(deep.as_ref()).is_err());
            drop(deep);

            let objects = nested_objects(300_000);
            let deep = decode(Some(&objects)).ok().flatten();
            assert_eq!(
                detail_member(deep.as_ref()).ok().as_deref(),
                Some(r#"{"a":{"type":"str","required":false,"default":null}}"#)
            );
            assert_eq!(
                stored(deep.as_ref()).ok().flatten().as_ref(),
                Some(&objects)
            );
            drop(deep);

            let spec = format!(r#"{{"v": {{"default": {arrays}}}}}"#);
            let rendered = decode(Some(&spec))
                .ok()
                .flatten()
                .and_then(|variables| detail_member(Some(&variables)).ok());
            assert_eq!(
                rendered,
                Some(format!(
                    r#"{{"v":{{"type":"str","required":false,"default":{arrays}}}}}"#
                ))
            );

            let body = format!(r#"{{"content": "Body", "variables": {spec}}}"#);
            let saved = match loads_body(body.as_bytes()).map(|body| body.member("variables")) {
                Ok(Member::Object(variables)) if variables.storable() => {
                    stored(Some(&variables)).ok().flatten()
                }
                _ => None,
            };
            assert_eq!(saved, Some(spec));
            let refused = format!("{}NaN{}", "[".repeat(1_000_000), "]".repeat(1_000_000));
            assert!(loads(refused.as_bytes()).is_ok_and(|value| !value.storable()));
        })
        .expect("a test thread starts")
        .join()
}

/// `pydantic_core.to_json` writes a value at level 255, scalar or container, and raises on
/// one at level 256. The conversion stops there, so a value as deep as the route's body
/// allows is refused on a thread with a 256 KiB stack.
#[test]
fn to_json_stops_at_python_nesting_limit() -> std::thread::Result<()> {
    let written = |text: &str| {
        loads(text.as_bytes())
            .and_then(|value| value.to_json())
            .map(|value| crate::json::dumps(&value))
            .map_err(|error| error.to_string())
    };
    let scalar = |containers: usize| nested_arrays(containers).replacen("[]", "[1]", 1);
    let refused = Err("a value is nested past 255 levels".to_owned());
    for (allowed, past) in [
        (nested_arrays(255), nested_arrays(256)),
        (scalar(254), scalar(255)),
        (nested_objects(254), nested_objects(255)),
    ] {
        assert_eq!(written(&allowed), Ok(allowed));
        assert_eq!(written(&past), refused);
    }
    let floats = r#"{"a": [NaN, Infinity, -Infinity, 1.5], "b": 12345678901234567890123}"#;
    assert_eq!(written(floats), Ok(floats.to_owned()));
    let lone = Err("a lone surrogate has no UTF-8 form".to_owned());
    assert_eq!(written(r#"[{"\ud800": 1}]"#), lone);
    assert_eq!(written(r#"["\ud800"]"#), lone);

    std::thread::Builder::new()
        .stack_size(256 << 10)
        .spawn(move || assert_eq!(written(&nested_arrays(1_000_000)), refused))
        .expect("a test thread starts")
        .join()
}

/// The loader then `from_row` on Python 3.14, as `json.dumps` of the result: a
/// container reads with every object's keys sorted, a string-held value as written, a
/// falsy scalar as no variables, and a truthy non-string scalar fails.
#[test]
fn containers_read_sorted_and_strings_read_as_written() {
    let read = |text: &str| decode(Some(text)).map(|value| value.as_ref().map(dumped));
    assert_eq!(
        read(r#"{"é": 1, "z": 2, "a": {"y": 3, "b": 4}}"#).ok(),
        Some(Some(
            r#"{"a": {"b": 4, "y": 3}, "z": 2, "\u00e9": 1}"#.to_owned()
        ))
    );
    assert_eq!(
        read(r#""{\"z\": 1, \"a\": 2}""#).ok(),
        Some(Some(r#"{"z": 1, "a": 2}"#.to_owned()))
    );
    assert_eq!(read("\"\"").ok(), Some(None));
    assert_eq!(read("0").ok(), Some(None));
    assert!(read("5").is_err());
    assert!(read("true").is_err());
}

/// A save that inherits a row's variables stores the text Python's prompt storage writes
/// for the same value, `json.dumps` with the non-finite floats and lone surrogate escapes
/// included, for PostgreSQL to refuse; Starlette's render refuses them itself. Python's
/// own save never inherits: it stores the variables of the content's frontmatter.
#[test]
fn stored_text_keeps_what_the_render_refuses() {
    let row = |text: &str| decode(Some(text)).ok().flatten();
    let nan = row(r#""{\"v\": {\"default\": NaN}}""#);
    assert_eq!(
        stored(nan.as_ref()).ok().flatten().as_deref(),
        Some(r#"{"v": {"default": NaN}}"#)
    );
    assert!(detail_member(nan.as_ref()).is_err());
    let surrogate = row(r#""{\"\\ud800\": null}""#);
    assert_eq!(
        stored(surrogate.as_ref()).ok().flatten().as_deref(),
        Some(r#"{"\ud800": null}"#)
    );
    assert!(detail_member(surrogate.as_ref()).is_err());
    assert_eq!(detail_member(None).ok().as_deref(), Some("{}"));
}
