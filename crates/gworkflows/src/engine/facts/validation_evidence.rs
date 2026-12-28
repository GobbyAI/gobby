//! Latest-turn validation evidence consumed by the stop gate.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::SystemTime;

use chrono::DateTime;
use gobby_runtime::classifier::{ValidationDetectionConfig, classify_validation_segments};
use gobby_sessions::transcripts::parser::{CliFormat, RawLine, TranscriptParser};
use gobby_sessions::transcripts::protocol::{ParseEvent, TranscriptRecord};
use regex::Regex;
use serde_json::{Map, Value};
use time::OffsetDateTime;

use super::validation_cover::{ValidationOutcome, ValidationRun, ValidationSegment};
use crate::condition::helpers::paths::casefold;
use crate::engine::observers::arm_time;
use crate::evidence::command_equivalence::classify_validation_command_equivalence;
use crate::evidence::latest_turn::{TurnBoundary, read_latest_turn};
use crate::evidence::outcomes::{
    EvidenceOutcome, ToolExecution, extract_outcome, extract_output, tool_execution,
};
use crate::evidence::{
    EvidenceReadUnavailable, SuffixRequest, TranscriptEvidenceReads, TranscriptScope,
};
use crate::normalize::pyre::py_strip;

static RECALL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A(?:uv run )?rtk recall ([0-9a-f]{12,64})(?: --full)?\z")
        .expect("valid RTK recall command pattern")
});
static RECALL_POINTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^[ \t]*\[full output: rtk recall ([0-9a-f]{12,64})\][ \t]*\r?$")
        .expect("valid RTK recall pointer pattern")
});

pub(super) struct TurnValidationEvidence {
    pub runs: Vec<ValidationRun>,
    pub boundary: Option<TurnBoundary>,
}

struct AssembledRun {
    run: ValidationRun,
    exit_code: Option<i64>,
    completed_at: OffsetDateTime,
    recovered_token: Option<String>,
    background: Option<background::BackgroundRun>,
}

impl AssembledRun {
    fn into_validation_run(mut self) -> Option<ValidationRun> {
        self.run.exit_code = self.exit_code.and_then(|code| i32::try_from(code).ok());
        (!self.run.categories.is_empty()).then_some(self.run)
    }
}

struct PendingCall {
    tool: String,
    args: Map<String, Value>,
    started_at: OffsetDateTime,
}

struct RunAssembly<'a> {
    source: CliFormat,
    window_start: Option<OffsetDateTime>,
    config: &'a ValidationDetectionConfig,
    order: u64,
    pending: HashMap<String, PendingCall>,
    runs: Vec<AssembledRun>,
}

impl RunAssembly<'_> {
    fn consume_record(&mut self, record: TranscriptRecord) {
        let timestamp = match &record {
            TranscriptRecord::Message(message) => &message.timestamp,
            TranscriptRecord::ToolEvent(event) => &event.timestamp,
            TranscriptRecord::GroupEnd => return,
        };
        let Some(at) = arm_time(&Value::String(timestamp.clone())) else {
            return;
        };
        if self.window_start.is_some_and(|floor| at < floor) {
            return;
        }
        self.order += 1;
        match record {
            TranscriptRecord::Message(message) => {
                if matches!(self.source, CliFormat::Claude) {
                    let pending = message
                        .tool_use_id
                        .as_deref()
                        .and_then(|id| self.pending.get(id));
                    background::recover_background(
                        &mut self.runs,
                        &message,
                        pending,
                        at,
                        self.order,
                    );
                }
                match (message.content_type.as_str(), message.tool_use_id) {
                    ("tool_use", Some(id)) if !id.is_empty() => {
                        self.begin(
                            id,
                            message.tool_name,
                            message.tool_input.unwrap_or_default(),
                            at,
                        );
                    }
                    ("tool_result", Some(id)) if !id.is_empty() => {
                        if let Some(pending) = self.pending.remove(&id) {
                            let result = Value::Object(Map::from_iter([
                                (
                                    "tool_result".into(),
                                    message.tool_result.map_or(Value::Null, Value::Object),
                                ),
                                ("raw_json".into(), Value::Object(message.raw_json)),
                            ]));
                            self.record_run(&id, &pending, &result, at);
                        }
                    }
                    _ => {}
                }
            }
            TranscriptRecord::GroupEnd => {}
            TranscriptRecord::ToolEvent(event) => match (event.phase.as_str(), event.call_id) {
                ("begin", Some(id)) if !id.is_empty() => {
                    self.begin(id, event.tool, event.arguments, at)
                }
                ("end", Some(id)) if !id.is_empty() => {
                    if let Some(pending) = self.pending.remove(&id) {
                        let result =
                            if let Some(error) = event.error.filter(|value| !value.is_null()) {
                                Value::Object(Map::from_iter([
                                    ("success".into(), Value::Bool(false)),
                                    ("error".into(), error),
                                    ("result".into(), event.result.unwrap_or(Value::Null)),
                                ]))
                            } else {
                                event.result.unwrap_or(Value::Null)
                            };
                        self.record_run(&id, &pending, &result, at);
                    }
                }
                _ => {}
            },
        }
    }

    fn begin(
        &mut self,
        id: String,
        tool: Option<String>,
        args: Map<String, Value>,
        at: OffsetDateTime,
    ) {
        self.pending.insert(
            id,
            PendingCall {
                tool: tool.unwrap_or_default(),
                args,
                started_at: at,
            },
        );
    }

    fn record_run(
        &mut self,
        call_id: &str,
        pending: &PendingCall,
        result: &Value,
        completed_at: OffsetDateTime,
    ) {
        // The landed outcome extractor resolves an incomplete walk as Unknown or Failure.
        let source = matches!(self.source, CliFormat::Claude).then_some("claude");
        if tool_execution(result, source) == ToolExecution::Unexecuted
            || !is_shell_tool(&pending.tool)
        {
            return;
        }
        let Some(command) = ["cmd", "command", "script"]
            .into_iter()
            .filter_map(|key| pending.args.get(key).and_then(Value::as_str).map(py_strip))
            .find(|value| !value.is_empty())
        else {
            return;
        };
        let mut run = self.build_run(command, pending.started_at, completed_at, result, result);
        if matches!(self.source, CliFormat::Claude) {
            background::bind_background(&mut run, pending, call_id);
        }
        self.push_run(run, result);
    }

    fn build_run(
        &self,
        command: &str,
        started_at: OffsetDateTime,
        completed_at: OffsetDateTime,
        result: &Value,
        outcome_fields: &Value,
    ) -> AssembledRun {
        let matches = classify_validation_segments(command, Some(self.config));
        let trustworthy = matches.first().map_or_else(
            || !classify_validation_command_equivalence(command).wrapped,
            |matched| matched.segment_count <= 1 && matched.shell_operators.is_empty(),
        );
        let mut seen_segments = HashSet::new();
        let mut segments = Vec::new();
        let mut seen_categories = HashSet::new();
        let mut categories = Vec::new();
        for matched in &matches {
            if !seen_segments.insert((&matched.normalized_command, &matched.categories)) {
                continue;
            }
            categories.extend(
                matched
                    .categories
                    .iter()
                    .filter(|category| seen_categories.insert(*category))
                    .cloned(),
            );
            segments.push(ValidationSegment {
                command: matched.normalized_command.clone(),
                categories: matched.categories.clone(),
            });
        }
        let (output, output_truncated) = extract_output(result);
        let (outcome, exit_code, _) =
            extract_outcome(outcome_fields, output.as_deref(), trustworthy);
        let retain_output = !segments.is_empty() || RECALL.is_match(py_strip(command));
        AssembledRun {
            run: ValidationRun {
                command: command.to_owned(),
                order: self.order,
                outcome: match outcome {
                    EvidenceOutcome::Success => ValidationOutcome::Success,
                    EvidenceOutcome::Failure => ValidationOutcome::Failure,
                    EvidenceOutcome::Unknown => ValidationOutcome::Unknown,
                },
                started_at,
                categories,
                output: if retain_output { output } else { None },
                output_truncated: retain_output && output_truncated,
                exit_code: None,
                validation_segments: segments,
            },
            exit_code,
            completed_at,
            recovered_token: None,
            background: None,
        }
    }

    fn push_run(&mut self, run: AssembledRun, result: &Value) {
        let command = py_strip(&run.run.command);
        let token = RECALL
            .captures(command)
            .filter(|_| !classify_validation_command_equivalence(command).wrapped)
            .map(|recall| recall[1].to_owned());
        self.runs.push(run);
        if let Some(token) = token {
            self.recover_recall(&token, result);
        }
    }

    fn recover_recall(&mut self, token: &str, result: &Value) {
        let Some((receipt, originals)) = self.runs.split_last_mut() else {
            return;
        };
        let (outcome, code, _) = extract_outcome(result, None, true);
        let Some(output) = receipt
            .run
            .output
            .as_deref()
            .filter(|output| !output.is_empty() && !output.contains("<persisted-output>"))
        else {
            return;
        };
        if outcome != EvidenceOutcome::Success || receipt.run.output_truncated {
            return;
        }
        receipt.run.outcome = ValidationOutcome::Success;
        receipt.exit_code = code;
        let mut candidates = originals.iter_mut().filter(|original| {
            original.run.outcome == ValidationOutcome::Failure
                && original
                    .run
                    .categories
                    .iter()
                    .any(|category| category == "test")
                && (original.recovered_token.as_deref() == Some(token)
                    || RECALL_POINTER
                        .captures_iter(original.run.output.as_deref().unwrap_or_default())
                        .any(|capture| &capture[1] == token))
        });
        if let Some(original) = candidates.next()
            && candidates.next().is_none()
        {
            original.run.output = Some(output.to_owned());
            original.run.output_truncated = false;
            original.recovered_token = Some(token.to_owned());
        }
    }
}

fn tool_basename(name: &str) -> String {
    let normalized = casefold(name).replace('-', "_");
    ["__", ".", "/"]
        .into_iter()
        .fold(normalized.as_str(), |name, separator| {
            name.rsplit_once(separator).map_or(name, |(_, leaf)| leaf)
        })
        .to_owned()
}

fn is_shell_tool(name: &str) -> bool {
    matches!(
        tool_basename(name).as_str(),
        "bash"
            | "exec_command"
            | "execute"
            | "execute_command"
            | "run_command"
            | "run_shell_command"
            | "run_terminal_command"
            | "shell"
            | "terminal"
    )
}

fn assemble_validation_runs(
    source: CliFormat,
    window_start: Option<OffsetDateTime>,
    config: &ValidationDetectionConfig,
    events: impl IntoIterator<Item = ParseEvent>,
) -> Vec<AssembledRun> {
    let mut state = RunAssembly {
        source,
        window_start,
        config,
        order: 0,
        pending: HashMap::new(),
        runs: Vec::new(),
    };
    for event in events {
        for outcome in event.codex_exec_outcomes {
            state.consume_codex_outcome(outcome);
        }
        for record in event.records {
            state.consume_record(record);
        }
    }
    state.runs
}

pub(super) fn derive_latest_turn_evidence(
    reads: &mut dyn TranscriptEvidenceReads,
    scope: &TranscriptScope,
    live_path: Option<&str>,
    window_start: Option<OffsetDateTime>,
    config: &ValidationDetectionConfig,
    saved_boundary: Option<&Value>,
) -> Result<TurnValidationEvidence, EvidenceReadUnavailable> {
    let path = live_path
        .filter(|path| !path.is_empty() && !path.ends_with(".gz"))
        .ok_or(EvidenceReadUnavailable)?;
    let source = match scope.provider.as_str() {
        "claude" => CliFormat::Claude,
        "codex" => CliFormat::Codex,
        "droid" => CliFormat::Droid,
        "grok" => CliFormat::Grok,
        "agy" => CliFormat::Agy,
        _ => return Err(EvidenceReadUnavailable),
    };
    let request = SuffixRequest {
        scope,
        tail_start: 0,
        tail_len: 0,
        suffix_start: 0,
    };
    let new_parser = || {
        TranscriptParser::new(source, Some(&scope.session), None, || {
            DateTime::from(SystemTime::now())
        })
    };
    let turn = {
        let mut handle = reads.open_suffix(&request)?;
        read_latest_turn(handle.as_mut(), path, saved_boundary, &new_parser)?
    };
    let raw = turn.lines.iter().map(|line| RawLine {
        text: &line.text,
        raw_line_no: line.raw_line_no,
    });
    let events = new_parser().parse_positioned_events(raw, 0);
    let runs = assemble_validation_runs(source, window_start, config, events)
        .into_iter()
        .filter_map(AssembledRun::into_validation_run)
        .collect();
    Ok(TurnValidationEvidence {
        runs,
        boundary: turn.boundary,
    })
}

mod background;
mod codex_outcomes;

#[cfg(test)]
mod tests;
