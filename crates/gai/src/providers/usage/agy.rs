//! Antigravity's capacity, read through its `/usage` command, which starts no agent turn
//! (Python `providers/usage.py`).

use std::sync::Arc;
use std::time::Duration;

use gobby_core::admission::json_decode_error;
use gobby_core::redaction::redact_and_bound;
use gobby_core::route_family::BoxFut;
use gobby_runtime::pystr::{repr, strip};
use serde_json::{Map, Value};

use super::components::UsageWindow;
use super::instant::Instant;
use super::reporter::{
    SupportRecord, SupportResolver, TransientFailure, UsageReport, UsageReporter,
};
use crate::AiState;
use crate::host::CommandError;
use crate::providers::version_gate;

const TIMEOUT: Duration = Duration::from_secs(15);
const REASON_MAX_CHARS: usize = 512;

/// Reads the installed Antigravity's version support and usage through the AI host.
pub struct AgyUsage {
    ai: Arc<AiState>,
}

impl AgyUsage {
    pub fn new(ai: Arc<AiState>) -> Self {
        Self { ai }
    }
}

impl SupportResolver for AgyUsage {
    fn resolve(&self) -> BoxFut<'_, SupportRecord> {
        Box::pin(async {
            version_gate::publish(&self.ai).await;
            let evidence = version_gate::peek(&self.ai);
            SupportRecord {
                installed_version: evidence.installed_version,
                supported: evidence.supported,
                reason: evidence.reason,
            }
        })
    }
}

impl UsageReporter for AgyUsage {
    fn report(&self) -> BoxFut<'_, Result<UsageReport, TransientFailure>> {
        Box::pin(async {
            // Runs the binary whose version was checked, not whatever PATH names by now.
            let evidence = version_gate::peek(&self.ai);
            let Some(program) = evidence.identity.as_ref().and_then(|id| id.path.to_str()) else {
                return Err(failure("command_failed", evidence.reason));
            };
            let argv = [program, "-p", "/usage", "--output-format", "json"];
            let output = self
                .ai
                .host()
                .run(&argv, TIMEOUT)
                .await
                .map_err(|error| match error {
                    CommandError::Timeout => failure(
                        "timeout",
                        format!("timed out after {} seconds", TIMEOUT.as_secs()),
                    ),
                    CommandError::NotFound => {
                        failure("command_failed", "No such file or directory".into())
                    }
                    CommandError::Other(reason) => failure("command_failed", reason),
                })?;
            if output.code != Some(0) {
                let reason = [&output.stderr, &output.stdout]
                    .into_iter()
                    .map(|text| strip(text))
                    .find(|text| !text.is_empty())
                    .map_or_else(
                        || match output.code {
                            Some(code) => format!("exit status {code}"),
                            None => "terminated by a signal".into(),
                        },
                        str::to_owned,
                    );
                return Err(failure("command_failed", reason));
            }
            let windows =
                parse(&output.stdout).map_err(|reason| failure("invalid_payload", reason))?;
            Ok(UsageReport {
                provider: "agy".into(),
                observed_at: Instant::now(),
                supported: true,
                windows,
            })
        })
    }
}

/// The reason reaches the HTTP response and may quote the command, which runs with the user's
/// stored login. Python returns it raw.
fn failure(code: &str, reason: String) -> TransientFailure {
    TransientFailure {
        code: code.into(),
        reason: redact_and_bound(&reason, REASON_MAX_CHARS)
            .unwrap_or_else(|_| "reason withheld".into()),
    }
}

/// The windows of one usage envelope; the errors are Python's messages.
fn parse(stdout: &str) -> Result<Vec<UsageWindow>, String> {
    if strip(stdout).is_empty() {
        return Err("command returned empty stdout".into());
    }
    let payload: Value = serde_json::from_str(stdout).map_err(|_| {
        let message = json_decode_error(stdout).map_or("Expecting value", |(_, message)| message);
        format!("stdout is not valid JSON: {message}")
    })?;
    let root = object(Some(&payload), "command envelope")?;
    if root.get("status").and_then(Value::as_str) != Some("SUCCESS") {
        return Err("command envelope status is not SUCCESS".into());
    }
    if root.get("num_turns").and_then(Value::as_f64) != Some(0.0) {
        return Err("usage command unexpectedly started an agent turn".into());
    }
    let command = object(root.get("command"), "command")?;
    if command.get("name").and_then(Value::as_str) != Some("usage") {
        return Err("command envelope is not a usage result".into());
    }
    let data = object(command.get("data"), "command data")?;

    let mut windows = Vec::new();
    for (index, group) in items(data.get("groups"), "command data groups")?
        .iter()
        .enumerate()
    {
        let label = format!("usage group {index}");
        let group = object(Some(group), &label)?;
        let group_name = text(group.get("name"), &format!("{label} name"))?;
        let label = format!("usage group {}", repr(group_name));
        for (index, bucket) in items(group.get("buckets"), &format!("{label} buckets"))?
            .iter()
            .enumerate()
        {
            let label = format!("{label} bucket {index}");
            let bucket = object(Some(bucket), &label)?;
            let name = text(bucket.get("name"), &format!("{label} name"))?;
            let label = format!("usage bucket {}", repr(name));
            let remaining = bucket
                .get("remaining_fraction")
                .and_then(Value::as_f64)
                .ok_or_else(|| format!("{label} remaining_fraction must be numeric"))?;
            if !(0.0..=1.0).contains(&remaining) {
                return Err(format!(
                    "{label} remaining_fraction must be between 0 and 1"
                ));
            }
            let resets_at = match bucket.get("reset_time") {
                None | Some(Value::Null) => None,
                Some(Value::String(at)) => Some(at.clone()),
                Some(_) => return Err(format!("{label} reset_time must be a string or null")),
            };
            windows.push(UsageWindow {
                label: format!("{group_name} — {name}"),
                used: 1.0 - remaining,
                limit: 1.0,
                unit: "fraction".into(),
                resets_at,
            });
        }
    }
    Ok(windows)
}

fn object<'a>(value: Option<&'a Value>, name: &str) -> Result<&'a Map<String, Value>, String> {
    value
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{name} must be an object"))
}

fn items<'a>(value: Option<&'a Value>, name: &str) -> Result<&'a [Value], String> {
    value
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
        .map(Vec::as_slice)
        .ok_or_else(|| format!("{name} must be a non-empty list"))
}

fn text<'a>(value: Option<&'a Value>, name: &str) -> Result<&'a str, String> {
    value
        .and_then(Value::as_str)
        .filter(|text| !strip(text).is_empty())
        .ok_or_else(|| format!("{name} must be a non-empty string"))
}
