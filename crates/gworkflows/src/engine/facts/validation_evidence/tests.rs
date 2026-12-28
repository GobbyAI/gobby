use std::io::{self, Cursor, Read, Seek, SeekFrom};

use gobby_runtime::classifier::ValidationDetectionConfig;
use gobby_sessions::transcripts::parser::CliFormat;
use gobby_sessions::transcripts::protocol::{
    ParseEvent, ParsedMessage, ParsedToolEvent, TranscriptRecord,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use super::{AssembledRun, assemble_validation_runs, derive_latest_turn_evidence};
use crate::engine::facts::validation_cover::{ValidationOutcome, ValidationRun};
use crate::engine::observers::arm_time;
use crate::evidence::{
    EvidenceReadUnavailable, ReverseRequest, SuffixRequest, TranscriptEvidenceReads,
    TranscriptHandle, TranscriptScope, hex,
};

#[derive(Deserialize)]
struct Case {
    name: String,
    input: Option<AssemblyInput>,
    derive_input: Option<DeriveInput>,
    answer: Value,
    internal_command_outcomes: Option<Value>,
}

#[derive(Deserialize)]
struct AssemblyInput {
    records: Vec<Value>,
    source: String,
    window_start: Option<Value>,
    config: ValidationDetectionConfig,
}

#[derive(Deserialize)]
struct DeriveInput {
    live_path: Option<String>,
    data: Option<String>,
    short_read: bool,
    window_start: Option<Value>,
    saved_boundary: Option<Value>,
}

#[derive(Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
enum Record {
    Message {
        at: String,
        kind: String,
        id: Option<String>,
        tool: Option<String>,
        args: Option<Map<String, Value>>,
        result: Option<Map<String, Value>>,
        raw: Map<String, Value>,
    },
    Direct {
        at: String,
        phase: String,
        id: Option<String>,
        tool: Option<String>,
        args: Map<String, Value>,
        result: Option<Value>,
        error: Option<Value>,
    },
}

impl Record {
    fn into_record(self) -> TranscriptRecord {
        match self {
            Self::Message {
                at,
                kind,
                id,
                tool,
                args,
                result,
                raw,
            } => TranscriptRecord::Message(ParsedMessage {
                role: if kind == "text" { "user" } else { "tool" }.to_owned(),
                content: Value::String(String::new()),
                content_type: kind,
                tool_name: tool,
                tool_input: args,
                tool_result: result,
                tool_use_id: id,
                timestamp: at,
                raw_json: raw,
                ..ParsedMessage::default()
            }),
            Self::Direct {
                at,
                phase,
                id,
                tool,
                args,
                result,
                error,
            } => TranscriptRecord::ToolEvent(ParsedToolEvent {
                phase,
                call_id: id,
                tool,
                arguments: args,
                result,
                error,
                timestamp: at,
                ..ParsedToolEvent::default()
            }),
        }
    }
}

fn expand(value: Value) -> Value {
    match value {
        Value::Object(mut object) => {
            if let Some(recipe) = object.remove("$repeat") {
                let (unit, count, middle, suffix): (String, usize, String, String) =
                    serde_json::from_value(recipe).expect("valid repeat recipe");
                let section = unit.repeat(count);
                Value::String(format!("{section}{middle}{section}{suffix}"))
            } else if let Some(recipe) = object.remove("$nest") {
                let (count, inner): (usize, Value) =
                    serde_json::from_value(recipe).expect("valid nesting recipe");
                (0..count).fold(inner, |inner, _| Value::Array(vec![inner]))
            } else {
                Value::Object(
                    object
                        .into_iter()
                        .map(|(key, value)| (key, expand(value)))
                        .collect(),
                )
            }
        }
        Value::Array(items) => Value::Array(items.into_iter().map(expand).collect()),
        other => other,
    }
}

fn assembly(input: AssemblyInput) -> Vec<AssembledRun> {
    let source = match input.source.as_str() {
        "claude" => CliFormat::Claude,
        "droid" => CliFormat::Droid,
        source => panic!("unexpected fixture provider {source}"),
    };
    let events = input.records.into_iter().enumerate().map(|(index, value)| {
        let record: Record = serde_json::from_value(value).expect("valid normalized record");
        // Expand only opaque payloads immediately before assembly, past serde_json's parser depth.
        let record = match record.into_record() {
            TranscriptRecord::Message(mut message) => {
                message.tool_result = message.tool_result.map(|fields| {
                    fields
                        .into_iter()
                        .map(|(key, value)| (key, expand(value)))
                        .collect()
                });
                TranscriptRecord::Message(message)
            }
            TranscriptRecord::ToolEvent(mut event) => {
                event.result = event.result.map(expand);
                TranscriptRecord::ToolEvent(event)
            }
            TranscriptRecord::GroupEnd => TranscriptRecord::GroupEnd,
        };
        ParseEvent {
            raw_line_no: index,
            parsed_index: index,
            records: vec![record],
            parser_safe: true,
            ..ParseEvent::default()
        }
    });
    assemble_validation_runs(
        source,
        input.window_start.as_ref().and_then(arm_time),
        &input.config,
        events,
    )
}

struct FixtureHandle {
    cursor: Cursor<Vec<u8>>,
    short_read: bool,
}

impl Read for FixtureHandle {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let limit = buffer.len().saturating_sub(usize::from(self.short_read));
        self.cursor.read(&mut buffer[..limit])
    }
}

impl Seek for FixtureHandle {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.cursor.seek(position)
    }
}

struct FixtureReads {
    scope: TranscriptScope,
    handle: Option<FixtureHandle>,
    open_count: usize,
}

impl TranscriptEvidenceReads for FixtureReads {
    fn open_reverse(
        &mut self,
        _: &ReverseRequest<'_>,
    ) -> Result<Box<dyn TranscriptHandle + '_>, EvidenceReadUnavailable> {
        panic!("latest-turn evidence must use the admitted suffix handle")
    }

    fn open_suffix(
        &mut self,
        request: &SuffixRequest<'_>,
    ) -> Result<Box<dyn TranscriptHandle + '_>, EvidenceReadUnavailable> {
        self.open_count += 1;
        assert_eq!(request.scope, &self.scope);
        assert_eq!(
            (request.tail_start, request.tail_len, request.suffix_start),
            (0, 0, 0)
        );
        let handle = self.handle.take().ok_or(EvidenceReadUnavailable)?;
        Ok(Box::new(handle))
    }
}

fn derive(input: DeriveInput) -> (Value, usize, usize) {
    let scope = TranscriptScope {
        session: "oracle".to_owned(),
        transcript: "admitted".to_owned(),
        provider: "claude".to_owned(),
    };
    let mut reads = FixtureReads {
        scope: scope.clone(),
        handle: input.data.map(|data| FixtureHandle {
            cursor: Cursor::new(data.into_bytes()),
            short_read: input.short_read,
        }),
        open_count: 0,
    };
    let expected_opens = usize::from(
        input
            .live_path
            .as_deref()
            .is_some_and(|path| !path.ends_with(".gz")),
    );
    let config = serde_json::from_value(json!({})).expect("default detection configuration");
    let actual = match derive_latest_turn_evidence(
        &mut reads,
        &scope,
        input.live_path.as_deref(),
        input.window_start.as_ref().and_then(arm_time),
        &config,
        input.saved_boundary.as_ref(),
    ) {
        Err(_) => json!({"status": "unavailable"}),
        Ok(evidence) => {
            json!({"status": "available", "runs": project(evidence.runs), "boundary": evidence.boundary})
        }
    };
    (actual, reads.open_count, expected_opens)
}

fn outcome_label(outcome: ValidationOutcome) -> &'static str {
    match outcome {
        ValidationOutcome::Success => "success",
        ValidationOutcome::Failure => "failure",
        ValidationOutcome::Unknown => "unknown",
    }
}

fn instant(at: OffsetDateTime) -> Value {
    json!([at.unix_timestamp(), at.nanosecond()])
}

fn project(runs: Vec<ValidationRun>) -> Vec<Value> {
    runs.into_iter().map(|run| {
        let output = run.output.map(|text| {
            let chars = text.chars().count();
            if chars < 512 { Value::String(text) } else {
                json!({"chars": chars, "sha256": hex(&Sha256::digest(text.as_bytes()))})
            }
        });
        let segments: Vec<_> = run.validation_segments.into_iter()
            .map(|segment| json!({"command": segment.command, "categories": segment.categories})).collect();
        json!({"command": run.command, "order": run.order, "outcome": outcome_label(run.outcome),
               "started_at": instant(run.started_at), "categories": run.categories, "output": output,
               "output_truncated": run.output_truncated, "exit_code": run.exit_code, "segments": segments})
    }).collect()
}

#[test]
fn validation_evidence_matches_python_and_documented_differences() {
    let fixture =
        include_str!("../../../../tests/fixtures/rule_1h_facts/validation_evidence.jsonl");
    let mut compared = 0;
    for row in fixture.lines() {
        let Case {
            name,
            input,
            derive_input,
            mut answer,
            internal_command_outcomes,
        } = serde_json::from_str(row).expect("valid validation evidence fixture");
        let actual = match (input, derive_input) {
            (Some(input), None) => {
                let runs = assembly(input);
                if let Some(expected) = internal_command_outcomes {
                    let commands: Vec<_> = runs
                        .iter()
                        .filter(|row| row.run.categories.is_empty())
                        .map(|row| json!([row.run.command, outcome_label(row.run.outcome)]))
                        .collect();
                    assert_eq!(
                        Value::Array(commands),
                        expected,
                        "{name}: internal command outcomes"
                    );
                }
                let validation = runs
                    .into_iter()
                    .filter_map(AssembledRun::into_validation_run)
                    .collect();
                Value::Array(project(validation))
            }
            (None, Some(input)) => {
                let (actual, opens, expected_opens) = derive(input);
                assert_eq!(opens, expected_opens, "{name}: host opens");
                actual
            }
            _ => panic!("{name}: fixture must select exactly one entry point"),
        };
        let runs = if answer.is_array() {
            answer.as_array_mut()
        } else {
            answer.get_mut("runs").and_then(Value::as_array_mut)
        };
        for run in runs.into_iter().flatten() {
            run["started_at"] =
                instant(arm_time(&run["started_at"]).expect("oracle start timestamp"));
        }
        assert_eq!(actual, answer, "{name}");
        compared += 1;
    }
    assert_eq!(compared, 47);
}

mod codex;

mod background;
