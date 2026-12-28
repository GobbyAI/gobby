//! The run totals and call counts a provider states in its transcript. Ported from Python's
//! sessions/reported_usage.py and sessions/usage_calls.py.

use std::collections::BTreeMap;
use std::io::Read;

use chrono::{DateTime, Datelike, TimeDelta, Utc};
use serde_json::{Map, Number, Value};

use crate::token_events::fromisoformat;
use crate::transcripts::parser::truthy;
use crate::transcripts::protocol::{ParsedMessage, TranscriptRecord};
use crate::transcripts::raw_read::TranscriptFile;
use crate::usage_ledger::ReportedRun;

/// The runs a transcript reports. Droid keeps its total in a file beside the transcript.
pub(crate) fn collect_runs(
    source: &str,
    text: &str,
    records: &[TranscriptRecord],
    file: TranscriptFile<'_>,
    session_started_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Vec<ReportedRun> {
    match source {
        "claude" => claude_runs(text),
        "grok" => records
            .iter()
            .filter_map(|record| match record {
                TranscriptRecord::Message(message) => grok_run(message, now),
                TranscriptRecord::ToolEvent(_) | TranscriptRecord::GroupEnd => None,
            })
            .collect(),
        "droid" => droid_run(file, session_started_at).into_iter().collect(),
        _ => Vec::new(),
    }
}

/// One run per process start, from its latest reading; the earlier line wins a tie.
fn claude_runs(text: &str) -> Vec<ReportedRun> {
    let mut latest = BTreeMap::<i64, ReportedRun>::new();
    for line in text.split('\n').filter(|line| line.contains("cost-state")) {
        let Some((start, run)) = serde_json::from_str(line)
            .ok()
            .and_then(|record| claude_run(&record))
        else {
            continue;
        };
        if latest
            .get(&start)
            .is_none_or(|current| run.observed_at > current.observed_at)
        {
            latest.insert(start, run);
        }
    }
    latest.into_values().collect()
}

fn claude_run(record: &Map<String, Value>) -> Option<(i64, ReportedRun)> {
    if record.get("type")?.as_str()? != "cost-state" {
        return None;
    }
    let start = whole(record.get("startTime")?.as_number()?)?;
    let cost = reading(record.get("totalCostUSD"))?.to_string();
    let started_at = DateTime::from_timestamp_millis(start).filter(in_calendar)?;
    // A duration that ends beyond the calendar is no duration; the cost stands.
    let wall = duration(record.get("totalDuration")).and_then(|wall| {
        let observed_at = started_at.checked_add_signed(TimeDelta::try_milliseconds(wall)?)?;
        in_calendar(&observed_at).then_some((wall, observed_at))
    });
    let run = ReportedRun {
        run_key: format!("claude:{start}"),
        source: "claude".into(),
        cost: Some(("usd", cost)),
        cost_complete: record.get("hasUnknownModelCost") != Some(&Value::Bool(true)),
        api_duration_ms: duration(record.get("totalAPIDuration")),
        wall_duration_ms: wall.map(|(wall, _)| wall),
        started_at,
        observed_at: wall.map_or(started_at, |(_, observed_at)| observed_at),
        model_usage: object(record.get("modelUsage")),
    };
    Some((start, run))
}

/// The years Python can read back.
fn in_calendar(at: &DateTime<Utc>) -> bool {
    (1..=9999).contains(&at.year())
}

fn grok_run(message: &ParsedMessage, now: DateTime<Utc>) -> Option<ReportedRun> {
    let usage = grok_turn(message)?;
    let at = fromisoformat(&message.timestamp).unwrap_or(now);
    let ticks = reading(usage.get("costUsdTicks")).map(|ticks| match ticks.as_f64() {
        // A float prints without an exponent of its own.
        Some(float) if ticks.is_f64() => float.to_string(),
        _ => ticks.to_string(),
    });
    Some(ReportedRun {
        run_key: format!("grok:{}", message.message_id.as_deref()?),
        source: "grok".into(),
        // 10^10 ticks are one dollar.
        cost: ticks.map(|ticks| ("usd", format!("{ticks}e-10"))),
        cost_complete: usage.get("usageIsIncomplete") != Some(&Value::Bool(true)),
        api_duration_ms: duration(usage.get("apiDurationMs")),
        wall_duration_ms: None,
        started_at: at,
        observed_at: at,
        model_usage: object(usage.get("modelUsage")),
    })
}

/// The usage of a completed Grok turn.
fn grok_turn(message: &ParsedMessage) -> Option<&Map<String, Value>> {
    if message.content_type != "turn_completed" {
        return None;
    }
    let raw = &message.raw_json;
    raw.get("params")
        .and_then(|params| params.get("update")?.as_object())
        .or_else(|| raw.get("update")?.as_object())?
        .get("usage")?
        .as_object()
}

fn droid_run(file: TranscriptFile<'_>, started_at: DateTime<Utc>) -> Option<ReportedRun> {
    let mut sidecar = file
        .open_beside(&file.path.with_extension("settings.json"))
        .ok()?;
    let modified = sidecar.metadata().ok()?.modified().ok()?;
    let mut text = String::new();
    sidecar.read_to_string(&mut text).ok()?;
    let data: Map<String, Value> = serde_json::from_str(&text).ok()?;
    let credits = reading(data.get("tokenUsage")?.get("factoryCredits"))?;
    Some(ReportedRun {
        run_key: "droid:session".into(),
        source: "droid".into(),
        cost: Some(("factory_credits", credits.to_string())),
        cost_complete: true,
        api_duration_ms: None,
        wall_duration_ms: duration(data.get("assistantActiveTimeMs")),
        started_at,
        // The file can be older than the session's row.
        observed_at: DateTime::from(modified).max(started_at),
        model_usage: Map::new(),
    })
}

/// How many provider calls one usage-bearing message covers, when the provider states it.
pub(crate) fn api_calls(source: &str, message: &ParsedMessage) -> Option<i32> {
    match source {
        "claude" => Some(claude_calls(&message.raw_json)),
        "codex" => (message.content_type == "usage").then_some(1),
        "grok" => grok_turn(message)
            .filter(|usage| usage.get("usageIsIncomplete") != Some(&Value::Bool(true)))
            .and_then(|usage| i32::try_from(usage.get("modelCalls")?.as_i64()?).ok())
            .filter(|calls| *calls >= 0),
        _ => None,
    }
}

fn claude_calls(raw: &Map<String, Value>) -> i32 {
    let calls = raw
        .get("usage")
        .filter(|usage| truthy(usage))
        .or_else(|| raw.get("message")?.get("usage"))
        .and_then(|usage| usage.get("iterations")?.as_array())
        .map_or(1, |iterations| {
            iterations
                .iter()
                .filter(|iteration| iteration["type"] == "message")
                .count()
        });
    i32::try_from(calls).unwrap_or(i32::MAX).max(1)
}

/// A number that is not negative.
fn reading(value: Option<&Value>) -> Option<&Number> {
    value?
        .as_number()
        .filter(|number| number.as_f64().is_some_and(|number| number >= 0.0))
}

fn duration(value: Option<&Value>) -> Option<i64> {
    whole(reading(value)?)
}

/// The whole part of a number that fits a bigint column.
fn whole(number: &Number) -> Option<i64> {
    number.as_i64().or_else(|| {
        let number = number.as_f64()?.trunc();
        (number >= i64::MIN as f64 && number < -(i64::MIN as f64)).then_some(number as i64)
    })
}

fn object(value: Option<&Value>) -> Map<String, Value> {
    value
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}
