use std::fs;
use std::path::PathBuf;

use chrono::Utc;
use serde_json::json;

use super::{GroupBoundary, TranscriptIndex};
use crate::transcripts::parser::{CliFormat, TranscriptParser};
use crate::transcripts::protocol::TranscriptRecord;
use crate::transcripts::reader::{ActivityCounts, LineSource, activity_counts};

#[test]
fn activity_counts_match_rendered_roles_and_agy_turn_count() {
    // Python transcript_reader.py:94–104, green4_activity_counts_oracle.json.
    let mut index =
        TranscriptIndex::empty(CliFormat::Claude, "fixture", &LineSource::Live { size: 1 });
    index.parsed_message_count = 8;
    for (group, role) in ["user", "assistant", "system", "assistant"]
        .into_iter()
        .enumerate()
    {
        index.boundaries.push(GroupBoundary {
            group_index: group,
            raw_line_start: group,
            byte_start: group as u64,
            parsed_index_start: group,
            resume_safe: true,
            role: role.into(),
            timestamp: "2026-08-27T12:00:00+00:00".into(),
            rendered_id: format!("fixture-{role}-{group}"),
        });
    }
    index
        .tool_first_open
        .extend([("one".into(), 1), ("two".into(), 3), ("three".into(), 5)]);
    let rendered = ActivityCounts {
        message_count: 8,
        turn_count: 2,
        tool_call_count: 3,
    };
    assert_eq!(activity_counts(&index, Some(9)), rendered);
    index.source = "agy".into();
    assert_eq!(
        activity_counts(&index, Some(9)),
        ActivityCounts {
            turn_count: 9,
            ..rendered
        }
    );
    assert_eq!(activity_counts(&index, None), rendered);
}

#[test]
fn droid_positioned_stream_keeps_the_last_assistant_for_usage() -> std::io::Result<()> {
    // Reuse the transcript and sidecar counts pinned by test_droid_parser.py:216–244.
    const FIXTURE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/sessions/transcripts/fixtures/droid/dbf95187-5fa4-43a0-b207-8c24f412baf7.jsonl"
    ));
    struct TestHome(PathBuf);
    impl Drop for TestHome {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let home = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    fs::create_dir(&home)?;
    let home = TestHome(home);
    let path = home.0.join("child-session.jsonl");
    for (id, input, output, cache_read) in [
        ("parent-session", 90_000, 800, 800_000),
        ("child-session", 95_000, 900, 850_000),
    ] {
        let sidecar = json!({"tokenUsage": {
            "inputTokens": input, "outputTokens": output, "cacheReadTokens": cache_read,
            "thinkingTokens": 0, "cacheCreationTokens": 0,
        }});
        fs::write(
            home.0.join(format!("{id}.settings.json")),
            sidecar.to_string(),
        )?;
    }
    let mut lines = FIXTURE.lines();
    let mut session_start: serde_json::Value = serde_json::from_str(lines.next().unwrap())?;
    session_start["parent"] = "parent-session".into();
    let first = session_start.to_string();
    let mut parser = TranscriptParser::new(CliFormat::Droid, None, Some(&path), Utc::now);
    parser.start_positioned();
    let mut index = 0;
    let mut last_assistant = None;
    let mut trailing_non_assistant = false;
    for (line_number, line) in std::iter::once(first.as_str()).chain(lines).enumerate() {
        let Some(event) = parser.parse_positioned_line(line, line_number, None, &mut index) else {
            continue;
        };
        for record in event.records {
            if let TranscriptRecord::Message(message) = record {
                trailing_non_assistant = message.role != "assistant";
                if !trailing_non_assistant {
                    last_assistant = Some(message.index);
                }
            }
        }
    }
    assert!(trailing_non_assistant);
    let adjustments = parser.finalize();
    assert_eq!(adjustments.len(), 1);
    assert_eq!(Some(adjustments[0].parsed_index), last_assistant);
    assert_eq!(adjustments[0].field, "usage");
    assert_eq!(
        adjustments[0].value,
        json!({
            "input_tokens": 5000, "output_tokens": 100,
            "cache_creation_tokens": 0, "cache_read_tokens": 50000,
        })
    );
    Ok(())
}
