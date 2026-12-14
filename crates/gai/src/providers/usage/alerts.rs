//! Quota incident state and its rising edges (Python `providers/quota_alerts.py`, the
//! ordinary quota transition; pane-hint alerts are carried unchanged by the service).

use std::sync::LazyLock;

use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};

use super::components::{ComponentState, QuotaComponent};
use super::instant::Instant;

/// A window at or above this percent of its limit raises a warning.
const WARN_PERCENT: f64 = 90.0;
/// A measured exhausted window shows its scope exhausted for this long.
const FRESHNESS_MICROS: i64 = 900 * 1_000_000;
/// The details section this transition owns.
pub const QUOTA_SECTION: &str = "quota_alerts";

/// One rising edge. Measured fields stay `None` unless the provider supplied them.
#[derive(Clone, Debug, PartialEq)]
pub struct AlertEdge {
    pub provider: String,
    pub kind: &'static str,
    pub window: Option<String>,
    pub percent: Option<i64>,
    pub resets_at: Option<String>,
    pub credit_balance: Option<String>,
}

impl AlertEdge {
    fn new(provider: &str, kind: &'static str) -> Self {
        Self {
            provider: provider.to_owned(),
            kind,
            window: None,
            percent: None,
            resets_at: None,
            credit_balance: None,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "provider": self.provider,
            "kind": self.kind,
            "window": self.window,
            "percent": self.percent,
            "resets_at": self.resets_at,
            "credit_balance": self.credit_balance,
        })
    }
}

/// Where committed edges go, one call per edge in order (Python `AlertSink`). A sink keeps
/// its own failures and bounds: the service awaits each call and continues.
///
/// The binding adapters (OBS, SES-3B and AG-2 bind their own) own the operator delivery
/// contract of Python `build_operator_alert_sink` (`quota_alerts.py:188-209`): its 10 second
/// bound on each delivery, the INFO log when no channel is configured, and the failure logs
/// (`capacity_service.py:487-492` logs a sink failure and continues with the next edge).
pub trait AlertSink: Send + Sync {
    fn send(&self, edge: AlertEdge) -> BoxFut<'_, ()>;
}

/// The next `quota_alerts` section and the edges `admitted` raises (`transition`).
///
/// `admitted` carries only the components the merge accepted. Window levels rise within one
/// reset epoch and rearm when a later reset arrives. A hard episode alerts once per scope and
/// limit; its reached flag follows each scope's newest reading, and only a verified recovery
/// of the episode resets it.
pub fn transition(
    previous_details: &Map<String, Value>,
    provider: &str,
    admitted: &[QuotaComponent],
) -> (Map<String, Value>, Vec<AlertEdge>) {
    let mut state = mapping(previous_details.get(QUOTA_SECTION)).clone();
    let mut edges = Vec::new();
    for component in admitted {
        if component.window.is_some() {
            window_transition(&mut state, provider, component, &mut edges);
        } else if component.state == ComponentState::Exhausted {
            episode_transition(&mut state, provider, component, &mut edges);
        } else if component.verified_recovery {
            if section(&mut state, "episodes")
                .remove(&component.key)
                .is_some_and(|entry| !entry.is_null())
            {
                edges.push(AlertEdge::new(provider, "reset"));
            }
        } else {
            let warned = section(&mut state, "warned");
            if component.metadata.get("warning") == Some(&Value::Bool(true)) {
                if !warned.contains_key(&component.key) {
                    warned.insert(component.key.clone(), Value::Bool(true));
                    edges.push(AlertEdge::new(provider, "warn"));
                }
            } else {
                warned.remove(&component.key);
            }
        }
    }
    let readings = scope_readings(admitted);
    for (scope, reading_at) in &readings {
        if let Some(reached) = scope_reached(admitted, scope) {
            reached_transition(
                &mut state,
                provider,
                scope,
                *reading_at,
                reached,
                &mut edges,
            );
        }
    }
    credit_transition(&mut state, provider, admitted, &readings, &mut edges);
    (state, edges)
}

fn window_transition(
    state: &mut Map<String, Value>,
    provider: &str,
    component: &QuotaComponent,
    edges: &mut Vec<AlertEdge>,
) {
    let Some(window) = component.window.as_ref() else {
        return;
    };
    if window.limit <= 0.0 {
        return;
    }
    let percent = window.used / window.limit * 100.0;
    let exhausted = window.used >= window.limit;
    let level = if exhausted {
        "exhausted"
    } else if percent >= WARN_PERCENT {
        "warn"
    } else {
        "ok"
    };
    let windows = section(state, "windows");
    let prior = mapping(windows.get(&component.key));
    let mut prior_level = prior
        .get("level")
        .map_or_else(|| "ok".to_owned(), python_str);
    let prior_epoch = parse_time(prior.get("epoch"));
    let epoch = component.resets_at;
    if let (Some(epoch), Some(prior_epoch)) = (epoch, prior_epoch)
        && epoch > prior_epoch
    {
        if prior_level != "ok" {
            let mut edge = AlertEdge::new(provider, "reset");
            edge.window = Some(window.label.clone());
            edges.push(edge);
        }
        "ok".clone_into(&mut prior_level);
    }
    let mut new_level = prior_level.clone();
    if rank(level) > rank(&prior_level) {
        level.clone_into(&mut new_level);
        let kind = if exhausted { "exhausted" } else { "warn" };
        let mut edge = AlertEdge::new(provider, kind);
        edge.window = Some(window.label.clone());
        // Python's int() truncates toward zero.
        edge.percent = Some(percent.trunc() as i64);
        edges.push(edge);
    }
    windows.insert(
        component.key.clone(),
        json!({
            "scope": component.scope,
            "level": new_level,
            "epoch": epoch.or(prior_epoch).map(|at| at.to_string()),
            "exhausted": exhausted,
            "observed_at": component.source_observed_at.to_string(),
        }),
    );
}

fn episode_transition(
    state: &mut Map<String, Value>,
    provider: &str,
    component: &QuotaComponent,
    edges: &mut Vec<AlertEdge>,
) {
    let episodes = section(state, "episodes");
    if episodes.contains_key(&component.key) {
        return;
    }
    episodes.insert(
        component.key.clone(),
        json!({
            "scope": component.scope,
            "tracks": component.metadata.contains_key("reached"),
            "reached": false,
            "observed_at": component.source_observed_at.to_string(),
        }),
    );
    edges.push(AlertEdge::new(provider, "exhausted"));
}

/// The newest source reading per scope, in first-seen scope order.
fn scope_readings(admitted: &[QuotaComponent]) -> Vec<(String, Instant)> {
    let mut readings: Vec<(String, Instant)> = Vec::new();
    for component in admitted {
        match readings
            .iter_mut()
            .find(|(scope, _)| *scope == component.scope)
        {
            Some((_, at)) => *at = (*at).max(component.source_observed_at),
            None => readings.push((component.scope.clone(), component.source_observed_at)),
        }
    }
    readings
}

/// A verified reached signal wins over a clear; a silent reading yields `None`.
fn scope_reached(admitted: &[QuotaComponent], scope: &str) -> Option<bool> {
    let flags: Vec<Option<bool>> = admitted
        .iter()
        .filter(|component| component.scope == scope)
        .map(|component| reached_flag(&component.metadata))
        .collect();
    if flags.contains(&Some(true)) {
        Some(true)
    } else if flags.contains(&Some(false)) {
        Some(false)
    } else {
        None
    }
}

/// `Some(true)` for a verified reached signal, `Some(false)` for an explicit clear: both
/// reached keys present, the type null and spend control false. A partial reading says
/// nothing, so it preserves the incident.
fn reached_flag(metadata: &Map<String, Value>) -> Option<bool> {
    let reached = mapping(metadata.get("reached"));
    let reached_type = reached.get("rate_limit_reached_type");
    let spend_control = reached.get("spend_control_reached");
    let named = matches!(reached_type, Some(Value::String(text)) if !text.is_empty());
    if named || spend_control == Some(&Value::Bool(true)) {
        return Some(true);
    }
    if reached_type == Some(&Value::Null) && spend_control == Some(&Value::Bool(false)) {
        return Some(false);
    }
    None
}

/// Apply a scope's reached flag to its tracked episodes; an older reading never applies.
fn reached_transition(
    state: &mut Map<String, Value>,
    provider: &str,
    scope: &str,
    reading_at: Instant,
    reached: bool,
    edges: &mut Vec<AlertEdge>,
) {
    for entry in section(state, "episodes").values_mut() {
        let Value::Object(item) = entry else {
            continue;
        };
        if item.get("scope").and_then(Value::as_str) != Some(scope)
            || item.get("tracks") != Some(&Value::Bool(true))
            || parse_time(item.get("observed_at")).is_some_and(|observed| reading_at < observed)
        {
            continue;
        }
        let was_reached = item.get("reached") == Some(&Value::Bool(true));
        item.insert("reached".to_owned(), Value::Bool(reached));
        item.insert("observed_at".to_owned(), json!(reading_at.to_string()));
        if reached && !was_reached {
            edges.push(AlertEdge::new(provider, "limit_reached"));
        }
    }
}

fn credit_transition(
    state: &mut Map<String, Value>,
    provider: &str,
    admitted: &[QuotaComponent],
    readings: &[(String, Instant)],
    edges: &mut Vec<AlertEdge>,
) {
    let mut credits: Vec<(&str, &Map<String, Value>)> = Vec::new();
    for component in admitted {
        if let Some(Value::Object(raw)) = component.metadata.get("credits")
            && !credits.iter().any(|(scope, _)| *scope == component.scope)
        {
            credits.push((component.scope.as_str(), raw));
        }
    }
    // Only a windowed reading can show that no window is exhausted; a windowless one keeps
    // drawing.
    let windowed = |scope: &str| {
        admitted
            .iter()
            .any(|component| component.scope == scope && component.window.is_some())
    };
    section(state, "credits");
    for (scope, raw) in credits {
        let Some(&(_, reading_at)) = readings.iter().find(|(seen, _)| seen == scope) else {
            continue;
        };
        let prior = mapping(section(state, "credits").get(scope)).clone();
        if parse_time(prior.get("observed_at")).is_some_and(|prior_at| reading_at < prior_at) {
            continue;
        }
        let mut drawing = prior.get("drawing") == Some(&Value::Bool(true));
        let prior_value = prior.get("value").and_then(Value::as_f64);
        let text = raw
            .get("balance")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let value = text.as_deref().and_then(balance_value);
        match (raw.get("has_credits"), value, prior_value) {
            (Some(Value::Bool(false)), _, _) => drawing = false,
            (Some(Value::Bool(true)), Some(value), Some(prior_value)) => {
                let exhausted = scope_exhausted(state, scope, reading_at);
                if value < prior_value && exhausted {
                    if !drawing {
                        let mut edge = AlertEdge::new(provider, "drawing_credits");
                        edge.credit_balance.clone_from(&text);
                        edges.push(edge);
                        drawing = true;
                    }
                } else if value >= prior_value || (windowed(scope) && !exhausted) {
                    drawing = false;
                }
            }
            _ => {}
        }
        let balance = if value.is_some() {
            json!(text)
        } else {
            prior.get("balance").cloned().unwrap_or(Value::Null)
        };
        section(state, "credits").insert(
            scope.to_owned(),
            json!({
                "balance": balance,
                "value": value.or(prior_value),
                "drawing": drawing,
                "observed_at": reading_at.to_string(),
            }),
        );
    }
}

/// A scope window measured exhausted within the freshness bound whose epoch is unknown or
/// later than the reading.
fn scope_exhausted(state: &Map<String, Value>, scope: &str, reading_at: Instant) -> bool {
    mapping(state.get("windows")).values().any(|entry| {
        let item = mapping(Some(entry));
        item.get("scope").and_then(Value::as_str) == Some(scope)
            && item.get("exhausted") == Some(&Value::Bool(true))
            && parse_time(item.get("observed_at"))
                .is_some_and(|observed| reading_at.since(observed) <= FRESHNESS_MICROS)
            && parse_time(item.get("epoch")).is_none_or(|epoch| epoch > reading_at)
    })
}

/// Python `float(text)`, kept only when finite and not negative.
fn balance_value(text: &str) -> Option<f64> {
    let trimmed = text.trim();
    let bytes = trimmed.as_bytes();
    // Python accepts an underscore between two digits; Rust's parser accepts none.
    let underscores_valid = bytes.iter().enumerate().all(|(index, byte)| {
        *byte != b'_'
            || (index > 0
                && bytes[index - 1].is_ascii_digit()
                && bytes.get(index + 1).is_some_and(u8::is_ascii_digit))
    });
    if !underscores_valid {
        return None;
    }
    let value: f64 = trimmed.replace('_', "").parse().ok()?;
    (value.is_finite() && value >= 0.0).then_some(value)
}

fn parse_time(value: Option<&Value>) -> Option<Instant> {
    value.and_then(Value::as_str).and_then(Instant::parse)
}

static EMPTY: LazyLock<Map<String, Value>> = LazyLock::new(Map::new);

/// `value` when it is an object, else an empty one.
fn mapping(value: Option<&Value>) -> &Map<String, Value> {
    match value {
        Some(Value::Object(map)) => map,
        _ => &EMPTY,
    }
}

/// The named object section of `state`, replacing a non-object value.
fn section<'a>(state: &'a mut Map<String, Value>, name: &str) -> &'a mut Map<String, Value> {
    let entry = state
        .entry(name)
        .and_modify(|value| {
            if !value.is_object() {
                *value = Value::Object(Map::new());
            }
        })
        .or_insert_with(|| Value::Object(Map::new()));
    match entry {
        Value::Object(map) => map,
        _ => unreachable!("the section is an object"),
    }
}

fn rank(level: &str) -> u8 {
    match level {
        "warn" => 1,
        "exhausted" => 2,
        _ => 0,
    }
}

/// Python `str()` of a persisted scalar level.
fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        other => other.to_string(),
    }
}
