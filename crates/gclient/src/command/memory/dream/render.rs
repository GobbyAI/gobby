use std::borrow::Cow;
use std::fmt::Write as _;
use std::io::{self, Write};

use serde::Serialize;
use serde_json::{ser::Formatter, Value};

use super::super::super::operator::{escape_terminal_text, OperatorOutput};
use super::super::super::rollback::python_repr;

pub(super) fn status(run: &Value, id: &str) -> OperatorOutput {
    let mut out = format!(
        "Dream run: {}\nStatus: {}\n",
        field(run, "id", id),
        field(run, "status", "unknown")
    );
    if run["checkpoint"].is_object() {
        out.push_str(&checkpoint(&run["checkpoint"]));
    }
    summary(&mut out, &run["summary"]);
    actions(&mut out, &run["plan"]);
    publication(&mut out, run);
    OperatorOutput {
        stdout: out,
        ..OperatorOutput::default()
    }
}

pub(super) fn revert(data: &Value, id: &str) -> OperatorOutput {
    let id = escape_terminal_text(id);
    let stdout = if data["already_reverted"] == true {
        format!("Dream run already reverted: {id}\n")
    } else {
        format!(
            "Reverted dream run: {id}\nRestored rows: {}\nDeleted created rows: {}\n",
            field(data, "restored", "0"),
            field(data, "deleted_created_memories", "0")
        )
    };
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}

pub(super) fn checkpoint(value: &Value) -> String {
    let mut out = format!(
        "[{}] scope={} pass={} batch={} completed={}",
        field(value, "phase", "unknown"),
        field(value, "scope", "unknown"),
        field(value, "pass_number", "1"),
        field(value, "batch_number", "0"),
        field(value, "completed", "0")
    );
    if !value["remaining"].is_null() {
        let _ = write!(out, " remaining={}", shown(&value["remaining"]));
    }
    let _ = write!(out, " mutations={}", field(value, "mutations", "0"));
    if present(&value["last_dependency_failure"]) {
        let _ = write!(out, " retry={}", shown(&value["last_dependency_failure"]));
    }
    out.push('\n');
    out
}

pub(super) fn terminal(run: &Value) -> OperatorOutput {
    let id = field(run, "id", "");
    let status = field(run, "status", "unknown");
    let value = &run["summary"];
    let plan = &run["plan"];
    let mut out = String::new();
    publication(&mut out, run);
    let _ = writeln!(out, "Dream run {id} {status}");
    if status == "completed" {
        if plan["aggregate"] == true {
            aggregate(&mut out, value, plan);
        } else if value["skip_consolidation"] == true {
            inventory(&mut out, value, plan);
        } else {
            summary(&mut out, &object_or_empty(value));
            actions(&mut out, plan);
        }
        return OperatorOutput {
            stdout: out,
            ..OperatorOutput::default()
        };
    }

    let checkpoint = &run["checkpoint"];
    let reason = if present(&checkpoint["stop_reason"]) {
        &checkpoint["stop_reason"]
    } else {
        &value["stop_reason"]
    };
    if present(reason) {
        let _ = writeln!(out, "Stop reason: {}", shown(reason));
    }
    if present(&run["error"]) {
        let _ = writeln!(out, "Error: {}", shown(&run["error"]));
    }
    let _ = writeln!(
        out,
        "Completed: {} candidate(s), {} mutation(s)",
        field(checkpoint, "completed", "0"),
        field(checkpoint, "mutations", "0")
    );
    if !checkpoint["remaining"].is_null() {
        let _ = writeln!(
            out,
            "Remaining: {} candidate(s)",
            shown(&checkpoint["remaining"])
        );
    }
    if present(&checkpoint["backlog"]) {
        let _ = writeln!(out, "Backlog: {}", document(&checkpoint["backlog"]));
    }
    OperatorOutput {
        exit: 1,
        stdout: out,
        ..OperatorOutput::default()
    }
}

fn publication(out: &mut String, run: &Value) {
    let value = &run["publication"];
    if !value.is_object() {
        return;
    }
    let _ = writeln!(
        out,
        "Report publication: {}",
        field(value, "status", "not_requested")
    );
    if present(&value["commit_sha"]) {
        let _ = writeln!(
            out,
            "{} @ {} ({})",
            field(value, "report_path", ""),
            shown(&value["commit_sha"]),
            field(value, "branch_name", "")
        );
    }
}

fn summary(out: &mut String, value: &Value) {
    if !value.is_object() {
        return;
    }
    let _ = writeln!(
        out,
        "Candidates reviewed: {}\nMutations: {}\nSnapshots: {}",
        field(value, "candidates_reviewed", "0"),
        field(value, "mutations", "0"),
        field(value, "snapshots", "0")
    );
    if present(&value["errors"]) {
        let _ = writeln!(out, "Errors: {}", shown(&value["errors"]));
    }
}

fn actions(out: &mut String, plan: &Value) {
    if plan["dry_run"] == true {
        if let Some(rows) = plan["actions"].as_array() {
            out.push_str("Proposed actions:\n");
            for action in rows.iter().filter(|action| action.is_object()) {
                let _ = writeln!(out, "{}", document(action));
            }
        }
    }
}

fn inventory(out: &mut String, value: &Value, plan: &Value) {
    let count = value
        .get("candidates_eligible")
        .map(shown)
        .unwrap_or_else(|| field(plan, "candidate_count", "0"));
    let _ = writeln!(out, "Inventory-only run: {count} candidate(s) eligible; consolidation skipped, candidates remain due.");
    if let Some(ids) = plan["candidate_ids"]
        .as_array()
        .filter(|ids| !ids.is_empty())
    {
        let suffix = if plan["candidate_ids_truncated"] == true {
            " (truncated)"
        } else {
            ""
        };
        let ids = ids.iter().map(shown).collect::<Vec<_>>().join(", ");
        let _ = writeln!(out, "Candidate IDs{suffix}: {ids}");
    }
}

fn aggregate(out: &mut String, value: &Value, plan: &Value) {
    let _ = write!(
        out,
        "Swept {}/{} project(s): {} mutation(s) total",
        field(value, "completed", "0"),
        field(value, "targets", "0"),
        field(value, "mutations", "0")
    );
    if present(&value["failed"]) {
        let _ = write!(out, ", {} failed", shown(&value["failed"]));
    }
    out.push('\n');
    let Some(runs) = plan["runs"].as_array() else {
        return;
    };
    for run in runs.iter().filter(|run| run.is_object()) {
        let scope = escape_terminal_text(
            run["project_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .unwrap_or("global"),
        );
        if run["success"] == true {
            let _ = write!(
                out,
                "  - {scope}: {} mutation(s)",
                field(run, "mutations", "0")
            );
            if present(&run["run_id"]) {
                let _ = write!(out, " (run {})", shown(&run["run_id"]));
            }
            out.push('\n');
        } else {
            let _ = writeln!(
                out,
                "  - {scope}: failed — {}",
                field(run, "error", "unknown error")
            );
        }
    }
}

fn object_or_empty(value: &Value) -> Cow<'_, Value> {
    if value.is_object() {
        Cow::Borrowed(value)
    } else {
        Cow::Owned(Value::Object(Default::default()))
    }
}

fn field<'a>(value: &'a Value, key: &str, fallback: &'a str) -> Cow<'a, str> {
    value
        .get(key)
        .map_or_else(|| escape_terminal_text(fallback), shown)
}

fn shown(value: &Value) -> Cow<'_, str> {
    match value {
        Value::String(text) => escape_terminal_text(text),
        Value::Null => Cow::Borrowed("None"),
        Value::Bool(true) => Cow::Borrowed("True"),
        Value::Bool(false) => Cow::Borrowed("False"),
        Value::Number(number) => Cow::Owned(number.to_string()),
        Value::Array(items) => Cow::Owned(format!(
            "[{}]",
            items.iter().map(nested).collect::<Vec<_>>().join(", ")
        )),
        Value::Object(fields) => Cow::Owned(format!(
            "{{{}}}",
            fields
                .iter()
                .map(|(key, value)| format!(
                    "{}: {}",
                    escape_terminal_text(&python_repr(key)),
                    nested(value)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn nested(value: &Value) -> String {
    match value {
        Value::String(text) => escape_terminal_text(&python_repr(text)).into_owned(),
        value => shown(value).into_owned(),
    }
}

fn present(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

/// Match the sorted, one-line JSON emitted by Python for actions and backlog.
fn document(value: &Value) -> String {
    let mut value = value.clone();
    value.sort_all_objects();
    let mut buffer = Vec::new();
    if value
        .serialize(&mut serde_json::Serializer::with_formatter(
            &mut buffer,
            SpacedJson,
        ))
        .is_err()
    {
        return String::new();
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

struct SpacedJson;

impl Formatter for SpacedJson {
    fn begin_array_value<W: Write + ?Sized>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W: Write + ?Sized>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.begin_array_value(writer, first)
    }

    fn begin_object_value<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b": ")
    }

    fn write_string_fragment<W: Write + ?Sized>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        for character in fragment.chars() {
            if character.is_ascii() && character != '\u{7f}' {
                writer.write_all(&[character as u8])?;
            } else {
                for unit in character.encode_utf16(&mut [0; 2]) {
                    write!(writer, "\\u{unit:04x}")?;
                }
            }
        }
        Ok(())
    }
}
