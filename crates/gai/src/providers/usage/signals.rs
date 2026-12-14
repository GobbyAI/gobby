//! Synchronous quota detection and normalization for raw transcript records.

use std::collections::HashMap;
use std::fmt::Write;

use chrono::{DateTime, Datelike, TimeDelta, Utc};
use gobby_core::json::{CANONICAL, Json, dumps};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{
    ComponentState, Instant, QuotaComponent, QuotaObservation, UsageWindow, component_key,
};

const CODEX_LIMIT_ID: &str = "codex";
const REACHED_FIELDS: [&str; 2] = ["rate_limit_reached_type", "spend_control_reached"];

/// A quota record and its position in the session transcript.
pub struct TranscriptQuotaSignal<'a> {
    pub record: &'a Map<String, Value>,
    pub observed_at: DateTime<Utc>,
    pub cursor: u64,
}

/// Folds the quota records from one session pass into one observation.
pub fn fold_transcript_quota(
    provider: &str,
    source_key: &str,
    signals: &[TranscriptQuotaSignal<'_>],
) -> Option<QuotaObservation> {
    let scope = format!("source:{source_key}");
    let mut components: Vec<QuotaComponent> = Vec::new();
    let mut indices = HashMap::new();
    for signal in signals {
        let Some(reading) = parse_reading(provider, signal.record, signal.observed_at) else {
            continue;
        };
        let Some(occurrence) = occurrence(provider, signal) else {
            continue;
        };
        let source = ComponentSource {
            provider,
            scope: &scope,
            observed_at: Instant::from_micros(signal.observed_at.timestamp_micros()),
            occurrence: &occurrence,
        };
        for component in reading.components(&source) {
            let index = *indices
                .entry(component.key.clone())
                .or_insert(components.len());
            if index == components.len() {
                components.push(component);
            } else if component.source_observed_at >= components[index].source_observed_at {
                components[index] = component;
            }
        }
    }
    (!components.is_empty()).then(|| QuotaObservation {
        provider: provider.to_owned(),
        components,
        source_version: "unknown".to_owned(),
    })
}

/// Reports whether a transcript record contains a quota reading for the provider.
pub fn reads_quota(
    provider: &str,
    record: &Map<String, Value>,
    observed_at: DateTime<Utc>,
) -> bool {
    parse_reading(provider, record, observed_at).is_some()
}

enum Reading<'a> {
    CodexLimits(CodexLimits<'a>),
    CodexCompletion,
    AgyIndividualQuota(DateTime<Utc>),
}

struct CodexLimits<'a> {
    raw: &'a Map<String, Value>,
    limit_id: &'a str,
    windows: [Option<CodexWindow<'a>>; 2],
    reached: bool,
}

struct CodexWindow<'a> {
    raw: &'a Map<String, Value>,
    minutes: i32,
    used: f64,
}

fn parse_reading<'a>(
    provider: &str,
    record: &'a Map<String, Value>,
    observed_at: DateTime<Utc>,
) -> Option<Reading<'a>> {
    match provider {
        "codex" => parse_codex(record),
        "agy" => agy_reset(record, observed_at).map(Reading::AgyIndividualQuota),
        _ => None,
    }
}

fn parse_codex(record: &Map<String, Value>) -> Option<Reading<'_>> {
    if record.get("type").and_then(Value::as_str) != Some("event_msg") {
        return None;
    }
    let payload = record.get("payload")?.as_object()?;
    match payload.get("type").and_then(Value::as_str) {
        Some("token_count") => payload
            .get("rate_limits")
            .and_then(Value::as_object)
            .and_then(parse_codex_limits)
            .map(Reading::CodexLimits),
        Some("task_complete") => {
            let error = payload.get("error")?.as_object()?;
            (error.get("codex_error_info")?.as_str()? == "usage_limit_exceeded")
                .then_some(Reading::CodexCompletion)
        }
        _ => None,
    }
}

fn parse_codex_limits(limits: &Map<String, Value>) -> Option<CodexLimits<'_>> {
    let limit_id = match limits.get("limit_id").filter(|value| !value.is_null()) {
        Some(value) => value.as_str().filter(|id| !id.is_empty())?,
        None => CODEX_LIMIT_ID,
    };

    let reached_field = limits.get("rate_limit_reached_type");
    let reached = reached_field.filter(|value| !value.is_null());
    if reached.is_some_and(|value| {
        !matches!(
            value.as_str(),
            Some(
                "rate_limit_reached"
                    | "workspace_owner_credits_depleted"
                    | "workspace_member_credits_depleted"
                    | "workspace_owner_usage_limit_reached"
                    | "workspace_member_usage_limit_reached"
            )
        )
    }) {
        return None;
    }
    let spend_control = limits.get("spend_control_reached");
    if spend_control.is_some_and(|value| !value.is_null() && !value.is_boolean()) {
        return None;
    }

    let mut windows = [None, None];
    for (slot, name) in windows.iter_mut().zip(["primary", "secondary"]) {
        if let Some(window) = limits.get(name).filter(|value| !value.is_null()) {
            *slot = Some(parse_codex_window(window)?);
        }
    }
    if let [Some(primary), Some(secondary)] = &windows
        && primary.minutes == secondary.minutes
    {
        return None;
    }

    let spend_control = spend_control.and_then(Value::as_bool);
    let reached = reached.is_some() || spend_control == Some(true);
    let clear = reached_field.is_some_and(Value::is_null) && spend_control == Some(false);
    (windows.iter().any(Option::is_some) || reached || clear).then_some(CodexLimits {
        raw: limits,
        limit_id,
        windows,
        reached,
    })
}

fn parse_codex_window(window: &Value) -> Option<CodexWindow<'_>> {
    let raw = window.as_object()?;
    let used = raw.get("used_percent")?.as_f64()?;
    let minutes = i32::try_from(raw.get("window_minutes")?.as_i64()?).ok()?;
    ((0.0..=100.0).contains(&used) && minutes > 0).then_some(CodexWindow { raw, minutes, used })
}

fn occurrence(provider: &str, signal: &TranscriptQuotaSignal<'_>) -> Option<String> {
    let record = signal
        .record
        .iter()
        .map(|(key, value)| (key.clone(), Json::from(value)))
        .collect();
    let identity = Json::Object(vec![
        ("provider".to_owned(), Json::Str(provider.to_owned())),
        ("record".to_owned(), Json::Object(record)),
        ("cursor".to_owned(), Json::Int(signal.cursor.to_string())),
    ]);
    let encoded = dumps(&identity, CANONICAL).ok()?;
    let digest = Sha256::digest(encoded.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    Some(hex)
}

struct ComponentSource<'a> {
    provider: &'a str,
    scope: &'a str,
    observed_at: Instant,
    occurrence: &'a str,
}

impl ComponentSource<'_> {
    fn component(&self, limit_id: &str, identity: &str, state: ComponentState) -> QuotaComponent {
        QuotaComponent {
            key: component_key(self.provider, self.scope, limit_id, identity),
            provider: self.provider.to_owned(),
            limit_id: limit_id.to_owned(),
            scope: self.scope.to_owned(),
            scope_known: false,
            state,
            source_observed_at: self.observed_at,
            occurrence: self.occurrence.to_owned(),
            resets_at: None,
            window: None,
            verified_recovery: false,
            metadata: Map::new(),
        }
    }
}

impl Reading<'_> {
    fn components(self, source: &ComponentSource<'_>) -> Vec<QuotaComponent> {
        match self {
            Self::CodexLimits(limits) => limits.components(source),
            Self::CodexCompletion => vec![source.component(
                CODEX_LIMIT_ID,
                "hard:usage_limit_exceeded",
                ComponentState::Exhausted,
            )],
            Self::AgyIndividualQuota(reset) => {
                let mut component =
                    source.component("agy", "hard:individual_quota", ComponentState::Exhausted);
                component.resets_at = Some(Instant::from_micros(reset.timestamp_micros()));
                vec![component]
            }
        }
    }
}

impl CodexLimits<'_> {
    fn components(self, source: &ComponentSource<'_>) -> Vec<QuotaComponent> {
        let reached = supplied_fields(self.raw, &REACHED_FIELDS);
        let metadata = codex_metadata(self.raw, &reached);
        let mut components = Vec::with_capacity(3);
        for window in self.windows.into_iter().flatten() {
            let state = if window.used >= 100.0 {
                ComponentState::Exhausted
            } else {
                ComponentState::Available
            };
            let mut component =
                source.component(self.limit_id, &format!("w:{}", window.minutes), state);
            component.resets_at = codex_reset(window.raw.get("resets_at"));
            component.window = Some(UsageWindow {
                label: match window.minutes {
                    300 => "five_hour".to_owned(),
                    10080 => "weekly".to_owned(),
                    minutes => format!("{minutes}m"),
                },
                used: window.used,
                limit: 100.0,
                unit: "percent".to_owned(),
                resets_at: None,
            });
            component.metadata = metadata.clone();
            components.push(component);
        }
        if self.reached {
            let mut component = source.component(
                self.limit_id,
                "hard:rate_limit_reached",
                ComponentState::Exhausted,
            );
            component.metadata = metadata;
            components.push(component);
        } else if components.is_empty() {
            let mut component =
                source.component(self.limit_id, "reached:clear", ComponentState::Available);
            component
                .metadata
                .insert("reached".to_owned(), Value::Object(reached));
            components.push(component);
        }
        components
    }
}

fn supplied_fields(raw: &Map<String, Value>, fields: &[&str]) -> Map<String, Value> {
    fields
        .iter()
        .filter_map(|&name| raw.get(name).map(|value| (name.to_owned(), value.clone())))
        .collect()
}

fn codex_metadata(raw: &Map<String, Value>, reached: &Map<String, Value>) -> Map<String, Value> {
    let mut metadata = Map::new();
    if let Some(plan_type) = raw
        .get("plan_type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        metadata.insert("plan_type".to_owned(), json!(plan_type));
    }
    if let Some(credits) = raw.get("credits").and_then(Value::as_object) {
        let mut allowed = supplied_fields(credits, &["has_credits", "unlimited", "balance"]);
        allowed.retain(|name, value| {
            if name == "balance" {
                value.is_string()
            } else {
                value.is_boolean()
            }
        });
        if !allowed.is_empty() {
            metadata.insert("credits".to_owned(), Value::Object(allowed));
        }
    }
    if !reached.is_empty() {
        metadata.insert("reached".to_owned(), Value::Object(reached.clone()));
    }
    metadata
}

fn codex_reset(raw: Option<&Value>) -> Option<Instant> {
    let seconds = raw?.as_f64()?;
    let whole = seconds.trunc();
    let micros = ((seconds - whole) * 1_000_000.0).round_ties_even() as i64;
    let timestamp = DateTime::from_timestamp(whole as i64, 0)?
        .checked_add_signed(TimeDelta::microseconds(micros))?;
    (1..=9999)
        .contains(&timestamp.year())
        .then(|| Instant::from_micros(timestamp.timestamp_micros()))
}

fn agy_reset(record: &Map<String, Value>, observed_at: DateTime<Utc>) -> Option<DateTime<Utc>> {
    if record.get("status").and_then(Value::as_str) != Some("ERROR") {
        return None;
    }
    let message = record
        .get("error")?
        .as_str()?
        .strip_prefix("Individual quota reached.")?;
    let mut duration = message
        .split("Resets in ")
        .skip(1)
        .find(|suffix| duration_part(suffix).is_some())?;
    let mut seconds = 0_i64;
    while let Some((digits, scale, rest)) = duration_part(duration) {
        let amount: i64 = digits.parse().ok()?;
        seconds = seconds.checked_add(amount.checked_mul(scale)?)?;
        duration = rest;
    }
    if seconds == 0 {
        return None;
    }
    let reset = observed_at.checked_add_signed(TimeDelta::try_seconds(seconds)?)?;
    (1..=9999).contains(&reset.year()).then_some(reset)
}

fn duration_part(input: &str) -> Option<(&str, i64, &str)> {
    let digits = input.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let scale = match *input.as_bytes().get(digits)? {
        b'h' => 3600,
        b'm' => 60,
        b's' => 1,
        _ => return None,
    };
    Some((&input[..digits], scale, &input[digits + 1..]))
}
