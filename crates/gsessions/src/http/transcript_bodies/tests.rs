use axum::http::header::{ETAG, LAST_MODIFIED};
use axum::http::{HeaderMap, HeaderValue};

use super::{
    MAX_RANGES, NDJSON, Piece, RangeError, multipart, parse_range, python_float, use_range,
};

#[test]
fn a_header_without_units_or_with_other_units_is_malformed() {
    assert_eq!(
        parse_range("0-5", 10),
        Err(RangeError::Malformed("Malformed range header."))
    );
    assert_eq!(
        parse_range("items=0-5", 10),
        Err(RangeError::Malformed("Only support bytes range"))
    );
    assert_eq!(parse_range(" BYTES =0-1", 10), Ok(vec![(0, 2)]));
}

#[test]
fn a_header_with_no_usable_range_is_malformed() {
    for header in ["bytes=", "bytes=-", "bytes=abc", "bytes=1", "bytes=x-2, ,"] {
        assert_eq!(
            parse_range(header, 10),
            Err(RangeError::Malformed(
                "Range header: range must be requested"
            )),
            "{header}"
        );
    }
}

#[test]
fn a_start_outside_the_file_is_unsatisfiable() {
    assert_eq!(parse_range("bytes=10-", 10), Err(RangeError::Unsatisfiable));
    assert_eq!(
        parse_range("bytes=0-1,12-14", 10),
        Err(RangeError::Unsatisfiable)
    );
    assert_eq!(parse_range("bytes=-3", 0), Err(RangeError::Unsatisfiable));
}

#[test]
fn an_end_before_its_start_is_malformed() {
    assert_eq!(
        parse_range("bytes=5-3", 10),
        Err(RangeError::Malformed(
            "Range header: start must be less than end"
        ))
    );
}

#[test]
fn open_and_suffix_ranges_clamp_to_the_file() {
    assert_eq!(parse_range("bytes=2-", 10), Ok(vec![(2, 10)]));
    assert_eq!(parse_range("bytes=2-100", 10), Ok(vec![(2, 10)]));
    assert_eq!(parse_range("bytes=-3", 10), Ok(vec![(7, 10)]));
    assert_eq!(parse_range("bytes=-30", 10), Ok(vec![(0, 10)]));
}

#[test]
fn overlapping_and_adjacent_ranges_merge_in_order() {
    assert_eq!(
        parse_range("bytes=7-8, 0-2,1-3", 10),
        Ok(vec![(0, 4), (7, 9)])
    );
    assert_eq!(parse_range("bytes=0-1,2-3", 10), Ok(vec![(0, 4)]));
}

#[test]
fn more_ranges_than_the_limit_serve_the_whole_file() {
    let many = vec!["0-0"; MAX_RANGES + 1].join(",");
    assert_eq!(parse_range(&format!("bytes={many}"), 10), Ok(Vec::new()));
    let limit = vec!["0-0"; MAX_RANGES].join(",");
    assert_eq!(parse_range(&format!("bytes={limit}"), 10), Ok(vec![(0, 1)]));
}

#[test]
fn mtime_text_matches_python_float_repr() {
    assert_eq!(python_float(1_700_000_000, 0), "1700000000.0");
    assert_eq!(python_float(1_733_760_000, 500_000_000), "1733760000.5");
    assert_eq!(
        python_float(1_700_000_000, 123_456_789),
        "1700000000.1234567"
    );
}

#[test]
fn if_range_needs_a_strong_validator_equal_to_the_response() {
    let mut headers = HeaderMap::new();
    headers.insert(ETAG, HeaderValue::from_static("\"abc-10\""));
    headers.insert(
        LAST_MODIFIED,
        HeaderValue::from_static("Tue, 14 Nov 2023 22:13:20 GMT"),
    );
    assert!(use_range(b"\"abc-10\"", &headers));
    assert!(use_range(b"Tue, 14 Nov 2023 22:13:20 GMT", &headers));
    assert!(!use_range(b"W/\"abc-10\"", &headers));
    assert!(!use_range(b"\"other\"", &headers));
}

#[test]
fn multipart_layout_and_length_match_starlette() {
    let file = b"0123456789";
    let ranges = [(0, 2), (5, 10)];
    let boundary = "b".repeat(26);
    let pieces = multipart(&ranges, &boundary, 10);
    let mut body = Vec::new();
    for piece in &pieces {
        match piece {
            Piece::Bytes(bytes) => body.extend_from_slice(bytes),
            Piece::Span(start, end) => {
                body.extend_from_slice(&file[*start as usize..*end as usize])
            }
        }
    }
    let expected = format!(
        "--{boundary}\r\nContent-Type: {NDJSON}\r\nContent-Range: bytes 0-1/10\r\n\r\n01\r\n\
         --{boundary}\r\nContent-Type: {NDJSON}\r\nContent-Range: bytes 5-9/10\r\n\r\n56789\r\n\
         --{boundary}--"
    );
    assert_eq!(String::from_utf8(body).unwrap(), expected);

    // Starlette's `generate_multipart` content length.
    let fixed = 49 + boundary.len() + NDJSON.len() + "10".len();
    let starlette: usize = ranges
        .iter()
        .map(|(start, end)| {
            start.to_string().len() + (end - 1).to_string().len() + fixed + (end - start) as usize
        })
        .sum::<usize>()
        + 4
        + boundary.len();
    let total: u64 = pieces.iter().map(Piece::len).sum();
    assert_eq!(total, starlette as u64);
}
