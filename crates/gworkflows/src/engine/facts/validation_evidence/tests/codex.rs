use chrono::{DateTime, Utc};
use gobby_sessions::execution_chain::chain::CodexNestedExecOutcome;
use gobby_sessions::transcripts::parser::{RawLine, TranscriptParser};

use super::*;

#[derive(Deserialize)]
struct CodexCase {
    name: String,
    events: Option<Vec<FixtureEvent>>,
    raw_lines: Option<Vec<String>>,
    parser_clock: Option<String>,
    native_identities: Option<Vec<String>>,
    ordinary_counts: Option<Vec<usize>>,
    window_start: Option<Value>,
    answer: Vec<Value>,
    internal_command_outcomes: Vec<Value>,
}

#[derive(Deserialize)]
struct FixtureEvent {
    records: Vec<Record>,
    native: Vec<FixtureOutcome>,
}

#[derive(Deserialize)]
struct FixtureOutcome {
    at: String,
    outer_call_id: String,
    index: usize,
    command: String,
    result: Map<String, Value>,
}

impl From<FixtureOutcome> for CodexNestedExecOutcome {
    fn from(outcome: FixtureOutcome) -> Self {
        Self {
            identity: format!("{}:{}", outcome.outer_call_id, outcome.index),
            timestamp: outcome.at,
            command: outcome.command,
            result: outcome
                .result
                .into_iter()
                .map(|(key, value)| (key, expand(value)))
                .collect(),
        }
    }
}

impl CodexCase {
    fn parse_events(&mut self) -> Vec<ParseEvent> {
        match (self.events.take(), self.raw_lines.take()) {
            (Some(events), None) => events
                .into_iter()
                .enumerate()
                .map(|(index, event)| ParseEvent {
                    raw_line_no: index,
                    parsed_index: index,
                    records: event.records.into_iter().map(Record::into_record).collect(),
                    codex_exec_outcomes: event.native.into_iter().map(Into::into).collect(),
                    parser_safe: true,
                    ..ParseEvent::default()
                })
                .collect(),
            (None, Some(lines)) => {
                let clock = self.parser_clock.as_deref().expect("fixture parser clock");
                let clock = DateTime::parse_from_rfc3339(clock)
                    .expect("valid fixed parser clock")
                    .with_timezone(&Utc);
                let mut parser = TranscriptParser::new(CliFormat::Codex, None, None, move || clock);
                let raw = lines.iter().enumerate().map(|(index, text)| RawLine {
                    text,
                    raw_line_no: index,
                });
                let events = parser.parse_positioned_events(raw, 0);
                if let Some(wanted) = &self.native_identities {
                    let actual: Vec<_> = events
                        .iter()
                        .flat_map(|event| &event.codex_exec_outcomes)
                        .map(|outcome| outcome.identity.as_str())
                        .collect();
                    assert!(
                        actual.into_iter().eq(wanted.iter().map(String::as_str)),
                        "{}: identities",
                        self.name
                    );
                }
                if let Some(wanted) = &self.ordinary_counts {
                    let actual: Vec<_> = events.iter().map(|event| event.records.len()).collect();
                    assert_eq!(actual, *wanted, "{}: ordinary record counts", self.name);
                } else {
                    assert!(
                        events.iter().any(|event| !event.records.is_empty()
                            && !event.codex_exec_outcomes.is_empty()),
                        "{}: expected native and ordinary records on the same line",
                        self.name,
                    );
                }
                events
            }
            _ => panic!("{}: fixture must select one event source", self.name),
        }
    }
}

#[test]
fn codex_native_validation_evidence_matches_python_and_d33() {
    let fixture =
        include_str!("../../../../../tests/fixtures/rule_1h_facts/validation_evidence_codex.jsonl");
    let config = serde_json::from_value(json!({})).expect("default detection configuration");
    let mut compared = 0;
    for row in fixture.lines() {
        let mut case: CodexCase = serde_json::from_str(row).expect("valid Codex fixture");
        let events = case.parse_events();
        let runs = assemble_validation_runs(
            CliFormat::Codex,
            case.window_start.as_ref().and_then(arm_time),
            &config,
            events,
        );
        let internal: Vec<_> = runs
            .iter()
            .filter(|row| row.run.categories.is_empty())
            .map(|row| json!([row.run.command, outcome_label(row.run.outcome)]))
            .collect();
        let validation = runs
            .into_iter()
            .filter_map(AssembledRun::into_validation_run)
            .collect();
        for run in &mut case.answer {
            run["started_at"] = instant(arm_time(&run["started_at"]).expect("oracle start time"));
        }
        assert_eq!(project(validation), case.answer, "{}", case.name);
        assert_eq!(
            internal, case.internal_command_outcomes,
            "{}: internal command outcomes",
            case.name
        );
        compared += 1;
    }
    assert_eq!(compared, 24);
}
