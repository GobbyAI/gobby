use std::fmt::Write as _;
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use chrono::{DateTime, Utc};
use gobby_sessions::transcripts::parser::{CliFormat, TranscriptParser};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::read_latest_turn;
use crate::evidence::TranscriptHandle;

const PATH: &str = "/fixture/live-transcript.jsonl";

fn hex(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut encoded, "{byte:02x}").expect("writing to String is infallible");
    }
    encoded
}

#[derive(Deserialize)]
struct Case {
    name: String,
    input: Input,
    answer: Value,
}

#[derive(Deserialize)]
struct Input {
    parts: Vec<BytePart>,
    boundary: Option<Value>,
    short_read: bool,
}

#[derive(Deserialize)]
struct BytePart {
    #[serde(flatten)]
    bytes: Bytes,
    repeat: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Bytes {
    Text(String),
    Hex(String),
}

struct ShortRead(Cursor<Vec<u8>>);

impl Read for ShortRead {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let limit = buf.len().saturating_sub(1);
        self.0.read(&mut buf[..limit])
    }
}

impl Seek for ShortRead {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.seek(pos)
    }
}

#[test]
fn latest_turn_read_matches_python() {
    let fixture = include_str!("../../../tests/fixtures/rule_1h_facts/latest_turn_read.jsonl");
    let mut compared = 0;
    for row in fixture.lines() {
        let Case {
            name,
            input,
            answer,
        } = serde_json::from_str(row).expect("valid latest-turn oracle row");
        let mut data = Vec::new();
        for part in input.parts {
            let bytes = match part.bytes {
                Bytes::Text(text) => text.into_bytes(),
                Bytes::Hex(hex) => {
                    assert_eq!(hex.len() % 2, 0, "{name}: even number of hex digits");
                    (0..hex.len())
                        .step_by(2)
                        .map(|offset| {
                            u8::from_str_radix(&hex[offset..offset + 2], 16)
                                .expect("byte recipe hex")
                        })
                        .collect()
                }
            };
            for _ in 0..part.repeat {
                data.extend_from_slice(&bytes);
            }
        }
        let cursor = Cursor::new(data);
        let mut handle: Box<dyn TranscriptHandle> = if input.short_read {
            Box::new(ShortRead(cursor))
        } else {
            Box::new(cursor)
        };
        let new_parser = || {
            TranscriptParser::new(
                CliFormat::Claude,
                Some("oracle"),
                Some(Path::new(PATH)),
                || DateTime::<Utc>::UNIX_EPOCH,
            )
        };
        let actual =
            match read_latest_turn(handle.as_mut(), PATH, input.boundary.as_ref(), new_parser) {
                Err(_) => json!({"status": "unavailable"}),
                Ok(turn) => {
                    let mut projection = String::new();
                    for line in &turn.lines {
                        let digest = hex(&Sha256::digest(line.text.as_bytes()));
                        writeln!(
                            projection,
                            "{}:{}:{digest}",
                            line.byte_offset, line.raw_line_no
                        )
                        .expect("string writes are infallible");
                    }
                    json!({
                        "status": "available",
                        "line_count": turn.lines.len(),
                    "lines_sha256": hex(&Sha256::digest(projection.as_bytes())),
                        "boundary": turn.boundary,
                    })
                }
            };
        assert_eq!(actual, answer, "{name}");
        compared += 1;
    }
    assert_eq!(compared, 28);
}
