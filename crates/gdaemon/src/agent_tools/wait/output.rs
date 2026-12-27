use std::{future::Future, time::Duration};

use gobby_agents::runs::RunStatus;
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep_until, timeout_at};

use super::terminal;

#[cfg(test)]
#[path = "output_tests.rs"]
mod tests;

const MAX_PATTERN_CHARS: usize = 2048;
const MAX_COMPILED_BYTES: usize = 1024 * 1024;
const MAX_SCAN_BYTES: usize = 256 * 1024;
pub(super) const CAPTURE_LINES: usize = 200;
const EXCERPT_CHARS: usize = 4096;
const OMISSION: &str = "\n… output omitted …\n";
const MAX_TIMEOUT: f64 = 300.0;
const CAPTURE_FAILURE_LIMIT: u8 = 3;

pub(super) fn refusal(code: &'static str, message: impl Into<String>) -> Value {
    json!({"success": false, "error": code, "message": message.into()})
}

pub(super) struct OutputWait {
    pattern: Regex,
    timeout: Duration,
    interval: Duration,
}

pub(super) enum Capture {
    Text(String),
    Gone,
    Failed,
}

pub(super) struct Sample {
    pub status: RunStatus,
    pub capture: Capture,
}

impl OutputWait {
    pub(super) fn new(pattern: &str, timeout: &Value, interval: &Value) -> Result<Self, Value> {
        if pattern.is_empty()
            || pattern.chars().take(MAX_PATTERN_CHARS + 1).count() > MAX_PATTERN_CHARS
        {
            return Err(refusal(
                "invalid_pattern",
                "pattern length must be between 1 and 2048 characters",
            ));
        }
        let pattern = RegexBuilder::new(pattern)
            .multi_line(true)
            .size_limit(MAX_COMPILED_BYTES)
            .dfa_size_limit(MAX_COMPILED_BYTES)
            .build()
            .map_err(|_| {
                refusal(
                    "invalid_pattern",
                    "invalid or unsupported regular expression",
                )
            })?;
        let timeout = number(timeout, "timeout_seconds")?.clamp(0.0, MAX_TIMEOUT);
        let interval = number(interval, "poll_interval_seconds")?.clamp(0.1, 30.0);
        Ok(Self {
            pattern,
            timeout: Duration::from_secs_f64(timeout),
            interval: Duration::from_secs_f64(interval),
        })
    }

    pub(super) async fn poll<F>(
        &self,
        initial_status: RunStatus,
        mut sample: impl FnMut() -> F,
    ) -> Value
    where
        F: Future<Output = Result<Sample, Value>>,
    {
        let deadline = Instant::now() + self.timeout;
        let mut status = initial_status;
        let mut consecutive_failures = 0;
        loop {
            let sample = match timeout_at(deadline, sample()).await {
                Ok(Ok(sample)) => sample,
                Ok(Err(response)) => return response,
                Err(_) => return unmatched("timeout", status),
            };
            status = sample.status;
            if let Capture::Text(text) = &sample.capture {
                let text = scanned_text(text);
                if self.pattern.is_match(text) {
                    return json!({"success": true, "matched": true, "excerpt": excerpt(text)});
                }
            }
            if terminal(status) {
                return unmatched("terminal", status);
            }
            match sample.capture {
                Capture::Text(_) => consecutive_failures = 0,
                Capture::Gone => return unmatched("pane_lost", status),
                Capture::Failed => {
                    consecutive_failures += 1;
                    if consecutive_failures == CAPTURE_FAILURE_LIMIT {
                        return refusal(
                            "capture_failed",
                            "terminal capture failed three consecutive times",
                        );
                    }
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return unmatched("timeout", status);
            }
            sleep_until((now + self.interval).min(deadline)).await;
        }
    }
}

fn number(value: &Value, name: &'static str) -> Result<f64, Value> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|value| value.is_finite())
        .ok_or_else(|| {
            refusal(
                "invalid_argument",
                format!("{name} must be a finite number"),
            )
        })
}

fn unmatched(reason: &'static str, status: RunStatus) -> Value {
    json!({"success": true, "matched": false, "reason": reason, "status": status.as_str()})
}

fn scanned_text(text: &str) -> &str {
    let mut start = text.len().saturating_sub(MAX_SCAN_BYTES);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let tail = &text[start..];
    match tail
        .strip_suffix('\n')
        .unwrap_or(tail)
        .rmatch_indices('\n')
        .nth(CAPTURE_LINES - 1)
    {
        Some((boundary, _)) => &tail[boundary + 1..],
        None => tail,
    }
}

fn excerpt(text: &str) -> String {
    if text.chars().take(EXCERPT_CHARS + 1).count() <= EXCERPT_CHARS {
        return text.to_owned();
    }
    let half = (EXCERPT_CHARS - OMISSION.chars().count()) / 2;
    let start = text.char_indices().nth(half).map_or(text.len(), |(i, _)| i);
    let end = text
        .char_indices()
        .rev()
        .nth(half - 1)
        .map_or(0, |(i, _)| i);
    format!("{}{OMISSION}{}", &text[..start], &text[end..])
}
