use std::fmt::Write as _;

use serde_json::Value;

use super::super::operator::escape_terminal_text;

fn field(value: &Value) -> String {
    match value {
        Value::Null => "n/a".to_owned(),
        Value::String(text) => escape_terminal_text(text).into_owned(),
        _ => escape_terminal_text(&value.to_string()).into_owned(),
    }
}

fn totals(label: &str, value: &Value) -> String {
    format!(
        "{label}: in={} out={} cache_write={} cache_read={}",
        field(&value["input_tokens"]),
        field(&value["output_tokens"]),
        field(&value["cache_creation_tokens"]),
        field(&value["cache_read_tokens"]),
    )
}

fn count(value: &Value, noun: &str) -> String {
    let number = value.as_u64().unwrap_or_default();
    let suffix = if number == 1 { "" } else { "s" };
    format!("{number} {noun}{suffix}")
}

fn capability(value: &Value) -> String {
    let mode = field(&value["mode"]);
    if value["reason"].is_null() {
        mode
    } else {
        format!("{mode} ({})", field(&value["reason"]))
    }
}

fn spend(amounts: &Value, runs: &Value, incomplete: &Value) -> String {
    let mut amounts: Vec<_> = amounts
        .as_object()
        .into_iter()
        .flatten()
        .map(|(unit, amount)| (unit.as_str(), field(amount)))
        .collect();
    amounts.sort_unstable_by_key(|(unit, _)| *unit);
    let mut head = amounts
        .into_iter()
        .map(|(unit, amount)| format!("{amount} {}", escape_terminal_text(unit)))
        .collect::<Vec<_>>()
        .join(", ");
    if head.is_empty() {
        head.push_str("no amount reported");
    }
    let _ = write!(head, " over {}", count(runs, "run"));
    if incomplete.as_u64().unwrap_or_default() > 0 {
        let _ = write!(head, ", {}", count(incomplete, "incomplete run"));
    }
    head
}

pub(super) fn ledger(page: &Value) -> String {
    let mut text = totals("totals", &page["totals"]);
    text.push('\n');
    for (source, stats) in page["totals"]["by_source"]
        .as_object()
        .into_iter()
        .flatten()
    {
        let partial = if stats["api_calls_complete"] == true {
            ""
        } else {
            " api_calls_complete=false"
        };
        let _ = writeln!(
            text,
            "  {} rows={} api_calls={}{partial}",
            totals(&escape_terminal_text(source), stats),
            field(&stats["rows"]),
            field(&stats["api_calls"]),
        );
    }
    for entry in page["coverage"].as_array().into_iter().flatten() {
        let source = field(&entry["source"]);
        let observed = &entry["spend_observed"];
        let amount = if observed["mode"] == "unknown" {
            format!("unknown ({})", field(&observed["reason"]))
        } else {
            spend(
                &observed["amounts"],
                &observed["runs"],
                &observed["incomplete_runs"],
            )
        };
        let _ = writeln!(
            text,
            "coverage {source}: tokens={} api_calls={} spend={}\nspend {source}: {amount}",
            capability(&entry["tokens"]),
            capability(&entry["api_calls"]),
            capability(&entry["spend"]),
        );
    }
    let reported = &page["spend"]["reported"];
    if reported["runs"].as_u64().unwrap_or_default() > 0 {
        let _ = writeln!(
            text,
            "reported spend: {}",
            spend(
                &reported["by_unit"],
                &reported["runs"],
                &reported["incomplete_runs"],
            )
        );
    }
    if let Some(unattributed) = page["spend"]["unattributed"]
        .as_array()
        .filter(|runs| !runs.is_empty())
    {
        let _ = writeln!(
            text,
            "unattributed spend: {}",
            count(&Value::from(unattributed.len()), "run"),
        );
    }
    let durations = &page["durations"];
    let _ = writeln!(
        text,
        "durations: active_span_ms={} claimed_ms={}\nattribution_since: {}\nnext_cursor: {}",
        field(&durations["active_span_ms"]),
        field(&durations["claimed_ms"]),
        field(&page["attribution_since"]),
        field(&page["next_cursor"]),
    );
    text
}

pub(super) fn quota(snapshot: &Value, text: &mut String) {
    let _ = writeln!(
        text,
        "{}: state={} supported={} reason={}",
        field(&snapshot["provider"]),
        field(&snapshot["state"]),
        field(&snapshot["supported"]),
        field(&snapshot["reason"]),
    );
    for window in snapshot["windows"].as_array().into_iter().flatten() {
        let percent = match (window["used"].as_f64(), window["limit"].as_f64()) {
            (Some(used), Some(limit)) if limit != 0.0 => format!("{:.1}%", used / limit * 100.0),
            _ => "n/a".to_owned(),
        };
        let _ = writeln!(
            text,
            "  {}: used={} limit={} used_percent={percent} resets={}",
            field(&window["label"]),
            field(&window["used"]),
            field(&window["limit"]),
            field(&window["resets_at"]),
        );
    }
    for (key, component) in snapshot["details"]["components"]
        .as_object()
        .into_iter()
        .flatten()
    {
        let _ = write!(text, "  component {}:", escape_terminal_text(key));
        for (name, value) in component.as_object().into_iter().flatten() {
            let _ = write!(text, " {}={}", escape_terminal_text(name), field(value));
        }
        text.push('\n');
    }
}
