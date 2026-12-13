use std::io::Write;

use flate2::Compression;
use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};
use reqwest::header::{CONTENT_ENCODING, HeaderMap, HeaderValue};

use super::{DecodeError, Decoder};

/// Text long enough to span several deflate symbols and more than one inflate step.
fn plain() -> Vec<u8> {
    (0..40_000u32)
        .flat_map(|n| format!("{n},").into_bytes())
        .collect()
}

fn encode(coding: &str, body: &[u8]) -> Vec<u8> {
    fn run<W: Write>(mut encoder: W, body: &[u8]) -> W {
        encoder.write_all(body).expect("encode");
        encoder
    }
    match coding {
        "gzip" => run(GzEncoder::new(Vec::new(), Compression::default()), body)
            .finish()
            .expect("gzip"),
        "deflate" => run(ZlibEncoder::new(Vec::new(), Compression::default()), body)
            .finish()
            .expect("zlib"),
        "raw" => run(
            DeflateEncoder::new(Vec::new(), Compression::default()),
            body,
        )
        .finish()
        .expect("raw deflate"),
        _ => unreachable!("test coding"),
    }
}

/// Decodes `encoded` as a `deflate` (zlib or raw) or `gzip` response, one chunk at a time.
fn decode(
    coding: &'static str,
    encoded: &[u8],
    chunk: usize,
    limit: usize,
) -> Result<Vec<u8>, DecodeError> {
    let header = if coding == "raw" { "deflate" } else { coding };
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_ENCODING, HeaderValue::from_static(header));
    let mut decoder = Decoder::new(&headers, limit)?;
    for piece in encoded.chunks(chunk) {
        decoder.write(piece)?;
    }
    decoder.finish()
}

#[test]
fn an_encoded_body_with_no_bytes_is_empty() {
    for coding in ["gzip", "deflate"] {
        assert!(
            matches!(decode(coding, &[], 1, 8), Ok(body) if body.is_empty()),
            "{coding}"
        );
    }
}

#[test]
fn every_coding_round_trips_across_chunk_boundaries() {
    let body = plain();
    for coding in ["gzip", "deflate", "raw"] {
        let encoded = encode(coding, &body);
        for chunk in [1, 7, encoded.len()] {
            assert!(
                matches!(decode(coding, &encoded, chunk, body.len()), Ok(ref out) if *out == body),
                "{coding} in {chunk}-byte chunks"
            );
        }
    }
}

#[test]
fn a_truncated_stream_is_a_terminal_decode_failure() {
    let body = plain();
    for coding in ["gzip", "deflate", "raw"] {
        let encoded = encode(coding, &body);
        for cut in [1, 4, encoded.len() / 2] {
            let truncated = &encoded[..encoded.len() - cut];
            assert!(
                matches!(
                    decode(coding, truncated, 7, usize::MAX),
                    Err(DecodeError::Invalid)
                ),
                "{coding} missing its last {cut} bytes"
            );
        }
    }
}

#[test]
fn bytes_after_the_stream_end_are_ignored() {
    let body = plain();
    for coding in ["gzip", "deflate", "raw"] {
        let mut encoded = encode(coding, &body);
        encoded.extend_from_slice(b"trailing");
        assert!(
            matches!(decode(coding, &encoded, 7, body.len()), Ok(ref out) if *out == body),
            "{coding}"
        );
    }
}

#[test]
fn the_cap_counts_decoded_bytes() {
    let body = plain();
    for coding in ["gzip", "deflate", "raw"] {
        let encoded = encode(coding, &body);
        assert!(
            matches!(
                decode(coding, &encoded, 7, body.len() - 1),
                Err(DecodeError::TooLarge)
            ),
            "{coding}"
        );
    }
}
