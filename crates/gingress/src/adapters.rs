use std::error::Error;
use std::fmt;

use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, NaiveTime, TimeDelta, Weekday};
use gobby_workflows::normalize::ShellError;
use serde_json::{Map, Value};

use crate::envelope::{AdapterDelivery, nonempty_string, python_strip, truthy};

use self::degradation::{AdapterDegradation, AdapterDegradationKind};

pub mod capabilities;
pub mod claude;
pub mod codex;
pub mod context_delivery;
pub mod context_limits;
pub mod degradation;
pub mod hook_types;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdapterKind {
    ClaudeCode,
    CodexHooks,
    Droid,
    Grok,
    Agy,
    Git,
}

pub fn select(source: &str) -> Option<AdapterKind> {
    Some(match source {
        "claude" => AdapterKind::ClaudeCode,
        "codex" => AdapterKind::CodexHooks,
        "droid" => AdapterKind::Droid,
        "grok" => AdapterKind::Grok,
        "agy" => AdapterKind::Agy,
        "git" => AdapterKind::Git,
        _ => return None,
    })
}

/// A provider's tool call that did not normalize. The shell error stays its source, so a caller
/// can tell a command that never parses from a checkout read that failed this time.
#[derive(Debug)]
struct ToolNormalizationError {
    provider: &'static str,
    error: ShellError,
}

impl fmt::Display for ToolNormalizationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { provider, error } = self;
        write!(f, "{provider} tool normalization failed: {error:?}")
    }
}

impl Error for ToolNormalizationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.error)
    }
}

/// The shell failure an adapter's translation ended on. Only a `Parse` is final: a checkout that
/// could not be read may be readable later.
pub fn shell_error<'a>(error: &'a (dyn Error + 'static)) -> Option<&'a ShellError> {
    std::iter::successors(Some(error), |&error| error.source())
        .find_map(|error| error.downcast_ref())
}

/// Shared translation boundary. Concrete adapters supply the workflow event and response types.
pub trait Adapter {
    type Event;
    type Response;
    type Error;

    fn kind(&self) -> AdapterKind;
    fn translate_to_hook_event(
        &self,
        delivery: &AdapterDelivery<'_>,
    ) -> Result<Option<Self::Event>, Self::Error>;
    fn translate_from_hook_response(
        &self,
        response: Self::Response,
    ) -> Result<Map<String, Value>, Self::Error>;

    fn handle_native(
        &self,
        delivery: &AdapterDelivery<'_>,
        dispatch: impl FnOnce(Self::Event) -> Result<Self::Response, Self::Error>,
    ) -> Result<Map<String, Value>, Self::Error> {
        match self.translate_to_hook_event(delivery)? {
            Some(event) => self.translate_from_hook_response(dispatch(event)?),
            None => Ok(Map::new()),
        }
    }
}

pub const ADAPTER_EMPTY_BLOCK_REASON_SENTINEL: &str =
    "Blocked by hook (ghook fallback — no reason forwarded; file a bug)";

#[derive(Clone, Copy)]
pub struct SessionMetadataOptions {
    pub session_id: bool,
    pub task_id: bool,
    pub tty: bool,
}

impl Default for SessionMetadataOptions {
    fn default() -> Self {
        Self {
            session_id: true,
            task_id: true,
            tty: true,
        }
    }
}

pub fn first_hook_metadata_lines(metadata: &Value) -> Vec<String> {
    session_metadata_lines(metadata, SessionMetadataOptions::default())
}

pub fn session_metadata_lines(metadata: &Value, options: SessionMetadataOptions) -> Vec<String> {
    let field = |key| {
        metadata
            .get(key)
            .filter(|value| truthy(value))
            .map(|value| {
                value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned)
            })
    };
    let Some(session_id) = field("session_id") else {
        return Vec::new();
    };
    if !metadata.get("_first_hook_for_session").is_some_and(truthy) {
        return Vec::new();
    }
    let mut lines = Vec::new();
    if options.session_id {
        let session = match field("session_ref") {
            Some(reference) => format!("{reference} ({session_id})"),
            None => session_id,
        };
        lines.push(format!("Gobby Session ID: {session}"));
    }
    for (key, label, enabled) in [
        ("external_id", "CLI-Specific Session ID (external_id)", true),
        ("parent_session_id", "parent_session_id", true),
        ("machine_id", "machine_id", true),
        ("project_id", "project_id", true),
        ("task_id", "Assigned Task", options.task_id),
        ("terminal_term_program", "terminal", true),
        ("terminal_tty", "tty", options.tty),
        ("terminal_parent_pid", "parent_pid", true),
    ] {
        if enabled && let Some(value) = field(key) {
            let suffix = if key == "task_id" {
                " (use this for task operations, NOT the session ID above)"
            } else {
                ""
            };
            lines.push(format!("{label}: {value}{suffix}"));
        }
    }
    lines
}

pub fn response_reason<'a>(decision: &str, reason: Option<&'a str>) -> Option<&'a str> {
    normalize_adapter_response_reason(decision, reason, "unknown", None, |_| {})
}

pub fn normalize_adapter_response_reason<'a>(
    decision: &str,
    reason: Option<&'a str>,
    provider: &str,
    hook_type: Option<&str>,
    record: impl FnOnce(AdapterDegradation<'_>),
) -> Option<&'a str> {
    if let Some(reason) = reason.map(python_strip).filter(|reason| !reason.is_empty()) {
        return Some(reason);
    }
    if matches!(decision, "deny" | "block") {
        record(AdapterDegradation {
            provider,
            hook_type: hook_type
                .filter(|name| !name.is_empty())
                .unwrap_or("unknown"),
            kind: AdapterDegradationKind::EmptyBlockSentinel,
            response_field: "reason",
            destination_channel: "reason",
            detail: None,
        });
        return Some(ADAPTER_EMPTY_BLOCK_REASON_SENTINEL);
    }
    None
}

pub fn system_message_has_session_banner(system_message: Option<&str>) -> bool {
    system_message.is_some_and(|message| message.contains("Gobby Session ID:"))
}

pub fn hook_event_timestamp(native: &Value, now: DateTime<FixedOffset>) -> DateTime<FixedOffset> {
    nonempty_string(native.get("_enqueued_at"))
        .and_then(parse_enqueued_at)
        .unwrap_or(now)
}

/// Parse the original enqueue time using the ingress ISO 8601 rules.
pub fn parse_enqueued_at(raw: &str) -> Option<DateTime<FixedOffset>> {
    let (date, suffix) = iso_date(raw)?;
    if suffix.is_empty() {
        return Some(date.and_time(NaiveTime::MIN).and_utc().fixed_offset());
    }
    // fromisoformat accepts a single Unicode date/time separator.
    let time = &suffix[suffix.chars().next()?.len_utf8()..];
    let zone_start = time.find(['+', '-', 'Z']).unwrap_or(time.len());
    let (clock, zone) = time.split_at(zone_start);
    let [hour, minute, second, micros] = iso_clock(clock)?;
    // fromisoformat reads 24:00 as midnight of the next day, inside the year range.
    let (date, hour) = match (hour, minute, second, micros) {
        (24, 0, 0, 0) => (date.succ_opt().filter(|next| next.year() <= 9999)?, 0),
        _ => (date, hour),
    };
    let local = date.and_hms_micro_opt(hour, minute, second, micros)?;
    if matches!(zone, "" | "Z") {
        return Some(local.and_utc().fixed_offset());
    }
    let sign = match zone.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let [hour, minute, second, micros] = iso_clock(&zone[1..])?;
    let seconds = i32::try_from(hour * 3600 + minute * 60 + second).ok()? * sign;
    let offset = FixedOffset::east_opt(seconds)?;
    let value = local.and_local_timezone(offset).single()?;
    if seconds == 0 || micros == 0 {
        Some(value)
    } else {
        // FixedOffset stores whole seconds. Retain the instant for fractional offsets.
        value.checked_sub_signed(TimeDelta::microseconds(i64::from(micros) * i64::from(sign)))
    }
}

fn iso_date(value: &str) -> Option<(NaiveDate, &str)> {
    let year: i32 = digits(value.get(..4)?)?.try_into().ok()?;
    if year == 0 {
        return None;
    }
    let tail = &value[4..];
    let (date, length) = if let Some(week) =
        tail.strip_prefix("-W").or_else(|| tail.strip_prefix('W'))
    {
        let extended = tail.starts_with('-');
        let number = digits(week.get(..2)?)?;
        let suffix = &week[2..];
        let day = if extended {
            suffix.strip_prefix('-')
        } else {
            Some(suffix)
        }
        .and_then(|suffix| suffix.as_bytes().first())
        .copied()
        .filter(u8::is_ascii_digit);
        let weekday = match day.unwrap_or(b'1') {
            b'1' => Weekday::Mon,
            b'2' => Weekday::Tue,
            b'3' => Weekday::Wed,
            b'4' => Weekday::Thu,
            b'5' => Weekday::Fri,
            b'6' => Weekday::Sat,
            b'7' => Weekday::Sun,
            _ => return None,
        };
        let width = if extended { 8 } else { 7 }
            + if day.is_some() {
                if extended { 2 } else { 1 }
            } else {
                0
            };
        (NaiveDate::from_isoywd_opt(year, number, weekday)?, width)
    } else if tail.starts_with('-') {
        if value.as_bytes().get(7) != Some(&b'-') {
            return None;
        }
        (
            NaiveDate::from_ymd_opt(year, digits(value.get(5..7)?)?, digits(value.get(8..10)?)?)?,
            10,
        )
    } else {
        (
            NaiveDate::from_ymd_opt(year, digits(value.get(4..6)?)?, digits(value.get(6..8)?)?)?,
            8,
        )
    };
    if !(1..=9999).contains(&date.year()) {
        return None;
    }
    Some((date, &value[length..]))
}

fn iso_clock(value: &str) -> Option<[u32; 4]> {
    let (clock, micros) = match value.split_once(['.', ',']) {
        Some((clock, fraction)) => {
            // A decimal mark is valid only after seconds (HHMMSS or HH:MM:SS).
            if !matches!(clock.len(), 6 | 8)
                || fraction.is_empty()
                || !fraction.bytes().all(|byte| byte.is_ascii_digit())
            {
                return None;
            }
            let width = fraction.len().min(6);
            (
                clock,
                digits(&fraction[..width])? * 10_u32.pow(u32::try_from(6 - width).ok()?),
            )
        }
        None => (value, 0),
    };
    let hour = digits(clock.get(..2)?)?;
    let pair = |start| digits(clock.get(start..start + 2)?);
    let (minute, second) = match clock.as_bytes() {
        [_, _] => (0, 0),
        [_, _, _, _] => (pair(2)?, 0),
        [_, _, b':', _, _] => (pair(3)?, 0),
        [_, _, _, _, _, _] => (pair(2)?, pair(4)?),
        [_, _, b':', _, _, b':', _, _] => (pair(3)?, pair(6)?),
        _ => return None,
    };
    Some([hour, minute, second, micros])
}

fn digits(value: &str) -> Option<u32> {
    if value.bytes().all(|byte| byte.is_ascii_digit()) {
        value.parse().ok()
    } else {
        None
    }
}

pub fn copy_platform_session_metadata(native: &Value, metadata: &mut Map<String, Value>) {
    const FIELD: &str = "_platform_session_id";
    if let Some(session_id) = nonempty_string(native.get(FIELD)) {
        metadata.insert(FIELD.to_owned(), Value::String(session_id.to_owned()));
    }
}

pub mod git;

pub mod acp;
pub mod grok;

pub mod droid;
pub mod help_routing;

pub mod agy;
