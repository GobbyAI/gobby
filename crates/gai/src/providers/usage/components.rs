//! Provider-neutral quota components: admission, the persisted shape, and freshness reads
//! (Python `quota_observations.py`).

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use super::UsageError;
use super::instant::Instant;

/// A component older than this reads stale.
const FRESHNESS_MICROS: i64 = 900 * 1_000_000;
/// The pane-hint dedupe records every write keeps, newest by detection time.
const PANE_HINT_LIMIT: usize = 64;

/// Pane-hint dedupe records by occurrence.
pub type PaneHints = BTreeMap<String, BTreeMap<String, String>>;

/// One normalized provider capacity window.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageWindow {
    pub label: String,
    pub used: f64,
    pub limit: f64,
    pub unit: String,
    pub resets_at: Option<String>,
}

impl UsageWindow {
    pub fn to_json(&self) -> Value {
        json!({
            "label": self.label,
            "used": self.used,
            "limit": self.limit,
            "unit": self.unit,
            "resets_at": self.resets_at,
        })
    }

    /// A numeric window is exhausted once used reaches a positive limit.
    pub fn is_exhausted(&self) -> bool {
        self.limit > 0.0 && self.used >= self.limit
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComponentState {
    Available,
    Exhausted,
}

impl ComponentState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Exhausted => "exhausted",
        }
    }
}

/// One independently timed limit reading keyed by provider, scope, and limit identity.
#[derive(Clone, Debug, PartialEq)]
pub struct QuotaComponent {
    pub key: String,
    pub provider: String,
    pub limit_id: String,
    pub scope: String,
    pub scope_known: bool,
    pub state: ComponentState,
    pub source_observed_at: Instant,
    pub occurrence: String,
    pub resets_at: Option<Instant>,
    pub window: Option<UsageWindow>,
    pub verified_recovery: bool,
    pub metadata: Map<String, Value>,
}

/// Verified components from one raw provider envelope or reporter snapshot.
#[derive(Clone, Debug)]
pub struct QuotaObservation {
    pub provider: String,
    pub components: Vec<QuotaComponent>,
    pub source_version: String,
}

/// The provider-level read state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotaState {
    Available,
    Exhausted,
    Stale,
    Unknown,
}

impl QuotaState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Exhausted => "exhausted",
            Self::Stale => "stale",
            Self::Unknown => "unknown",
        }
    }
}

/// Read-time view over retained components; windows hold only fresh numeric components.
#[derive(Clone, Debug)]
pub struct QuotaAggregate {
    pub state: QuotaState,
    pub windows: Vec<UsageWindow>,
    pub reason: Option<&'static str>,
    pub observed_at: Option<Instant>,
    pub details: Value,
}

/// The storage key for one limit; identity is a window type or hard-signal family.
pub fn component_key(provider: &str, scope: &str, limit_id: &str, identity: &str) -> String {
    [provider, scope, limit_id, identity].join("|")
}

/// Whether `incoming` replaces the retained reading.
fn admitted(existing: Option<&QuotaComponent>, incoming: &QuotaComponent) -> bool {
    let Some(existing) = existing else {
        return true;
    };
    if incoming.occurrence == existing.occurrence
        || incoming.source_observed_at <= existing.source_observed_at
    {
        // Same occurrence: duplicate. Older: refused. Same instant: duplicate or ambiguous.
        return false;
    }
    if let (Some(incoming_reset), Some(existing_reset)) = (incoming.resets_at, existing.resets_at)
        && incoming_reset < existing_reset
    {
        return false;
    }
    let recovery_verified = incoming.verified_recovery
        || matches!((incoming.resets_at, existing.resets_at), (Some(new), Some(old)) if new > old);
    existing.state != ComponentState::Exhausted
        || incoming.state == ComponentState::Exhausted
        || recovery_verified
}

/// Admit each incoming component independently; the merged map, and whether the last
/// outcome recorded for any key was an acceptance.
pub fn merge_components(
    existing: &BTreeMap<String, QuotaComponent>,
    incoming: &[QuotaComponent],
) -> (BTreeMap<String, QuotaComponent>, bool) {
    let mut merged = existing.clone();
    let mut outcomes = BTreeMap::new();
    for component in incoming {
        let accepted = admitted(merged.get(&component.key), component);
        outcomes.insert(component.key.as_str(), accepted);
        if accepted {
            merged.insert(component.key.clone(), component.clone());
        }
    }
    let any_accepted = outcomes.values().any(|accepted| *accepted);
    (merged, any_accepted)
}

/// Age every component independently and derive the provider-level read.
pub fn aggregate_components(
    components: &BTreeMap<String, QuotaComponent>,
    now: Instant,
) -> QuotaAggregate {
    let Some(observed_at) = components.values().map(|c| c.source_observed_at).max() else {
        return QuotaAggregate {
            state: QuotaState::Unknown,
            windows: Vec::new(),
            reason: None,
            observed_at: None,
            details: json!({}),
        };
    };
    let mut details = Map::new();
    let mut fresh = Vec::new();
    let mut any_stale = false;
    for (key, component) in components {
        let stale_reason = stale_reason(component, now);
        details.insert(key.clone(), component_detail(component, stale_reason));
        match stale_reason {
            None => fresh.push(component),
            Some(_) => any_stale = true,
        }
    }
    let (state, reason) = if fresh.iter().any(|c| c.state == ComponentState::Exhausted) {
        (
            QuotaState::Exhausted,
            Some("one or more usage windows exhausted"),
        )
    } else if any_stale {
        (QuotaState::Stale, Some("quota observation is stale"))
    } else {
        (QuotaState::Available, None)
    };
    QuotaAggregate {
        state,
        windows: fresh.iter().filter_map(|c| c.window.clone()).collect(),
        reason,
        observed_at: Some(observed_at),
        details: json!({ "components": details }),
    }
}

fn stale_reason(component: &QuotaComponent, now: Instant) -> Option<&'static str> {
    if now.since(component.source_observed_at) > FRESHNESS_MICROS {
        return Some("source_older_than_900s");
    }
    if component.resets_at.is_some_and(|reset| reset <= now) {
        return Some("reset_passed");
    }
    None
}

fn component_detail(component: &QuotaComponent, stale_reason: Option<&str>) -> Value {
    json!({
        "limit_id": component.limit_id,
        "scope": component.scope,
        "state": component.state.as_str(),
        "fresh": stale_reason.is_none(),
        "stale_reason": stale_reason,
        "source_observed_at": component.source_observed_at.to_string(),
        "resets_at": component.resets_at.map(|at| at.to_string()),
    })
}

/// The `quota_components` and `pane_hints` row sections; the pane hints keep the newest
/// `PANE_HINT_LIMIT` by detection time.
pub fn encode_quota_details(
    components: &BTreeMap<String, QuotaComponent>,
    pane_hints: &PaneHints,
) -> Result<(Value, Value), UsageError> {
    let encoded: Map<String, Value> = components
        .iter()
        .map(|(key, component)| (key.clone(), encode_component(component)))
        .collect();
    let mut hints = Vec::with_capacity(pane_hints.len());
    for (occurrence, hint) in pane_hints {
        let detected = match hint.get("detected_at") {
            None => None,
            Some(text) => Some(Instant::parse(text).ok_or_else(|| {
                UsageError::Corrupt(format!("pane hint {occurrence:?} detected_at is malformed"))
            })?),
        };
        hints.push((detected, occurrence, hint));
    }
    hints.sort_by_key(|(detected, _, _)| *detected);
    let newest: Map<String, Value> = hints
        .iter()
        .skip(hints.len().saturating_sub(PANE_HINT_LIMIT))
        .map(|(_, occurrence, hint)| ((*occurrence).clone(), json!(hint)))
        .collect();
    Ok((Value::Object(encoded), Value::Object(newest)))
}

fn encode_component(component: &QuotaComponent) -> Value {
    json!({
        "provider": component.provider,
        "limit_id": component.limit_id,
        "scope": component.scope,
        "scope_known": component.scope_known,
        "state": component.state.as_str(),
        "source_observed_at": component.source_observed_at.to_string(),
        "occurrence": component.occurrence,
        "resets_at": component.resets_at.map(|at| at.to_string()),
        "window": component.window.as_ref().map(UsageWindow::to_json),
        "verified_recovery": component.verified_recovery,
        "metadata": component.metadata,
    })
}

/// Parse the row details back into components and pane-hint dedupe records, as strictly as
/// Python's `decode_quota_details`.
pub fn decode_quota_details(
    details: &Map<String, Value>,
) -> Result<(BTreeMap<String, QuotaComponent>, PaneHints), UsageError> {
    let empty = Map::new();
    let section = |name: &str| match details.get(name) {
        None => Ok(&empty),
        Some(Value::Object(map)) => Ok(map),
        Some(_) => Err(corrupt(
            "provider capacity details must hold mapping sections",
        )),
    };
    let (raw_components, raw_hints) = (section("quota_components")?, section("pane_hints")?);
    let mut components = BTreeMap::new();
    for (key, value) in raw_components {
        components.insert(key.clone(), decode_component(key, value)?);
    }
    let mut hints = PaneHints::new();
    for (occurrence, value) in raw_hints {
        let hint = value
            .as_object()
            .and_then(|map| {
                map.iter()
                    .map(|(name, item)| Some((name.clone(), item.as_str()?.to_owned())))
                    .collect::<Option<BTreeMap<_, _>>>()
            })
            .ok_or_else(|| corrupt("persisted pane hint must be a mapping of strings"))?;
        hints.insert(occurrence.clone(), hint);
    }
    Ok((components, hints))
}

fn decode_component(key: &str, value: &Value) -> Result<QuotaComponent, UsageError> {
    let fail = |what: &str| corrupt(&format!("persisted quota component {key:?} {what}"));
    let value = value.as_object().ok_or_else(|| fail("must be a mapping"))?;
    let text = |name: &str| match value.get(name) {
        Some(Value::String(item)) if !item.is_empty() => Ok(item.clone()),
        _ => Err(fail(&format!("{name} must be a non-empty string"))),
    };
    let flag = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_bool)
            .ok_or_else(|| fail(&format!("{name} must be a boolean")))
    };
    let instant = |name: &str| match value.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Instant::parse(text)
            .map(Some)
            .ok_or_else(|| fail(&format!("{name} is malformed"))),
        Some(_) => Ok(None),
    };
    let source_observed_at =
        instant("source_observed_at")?.ok_or_else(|| fail("needs source_observed_at"))?;
    let metadata = match value.get("metadata") {
        None => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return Err(fail("metadata must be a mapping")),
    };
    let state = match value.get("state").and_then(Value::as_str) {
        Some("available") => ComponentState::Available,
        Some("exhausted") => ComponentState::Exhausted,
        _ => return Err(fail("has an invalid state")),
    };
    Ok(QuotaComponent {
        key: key.to_owned(),
        provider: text("provider")?,
        limit_id: text("limit_id")?,
        scope: text("scope")?,
        scope_known: flag("scope_known")?,
        state,
        source_observed_at,
        occurrence: text("occurrence")?,
        resets_at: instant("resets_at")?,
        window: decode_window(value.get("window"), &fail)?,
        verified_recovery: flag("verified_recovery")?,
        metadata,
    })
}

fn decode_window(
    value: Option<&Value>,
    fail: &dyn Fn(&str) -> UsageError,
) -> Result<Option<UsageWindow>, UsageError> {
    let window = match value {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Object(window)) => window,
        Some(_) => return Err(fail("window must be a mapping")),
    };
    let number = |name: &str| {
        window
            .get(name)
            .and_then(Value::as_f64)
            .ok_or_else(|| fail(&format!("window {name} must be numeric")))
    };
    let text = |name: &str| match window.get(name) {
        Some(Value::String(item)) if !item.is_empty() => Ok(item.clone()),
        _ => Err(fail(&format!("{name} must be a non-empty string"))),
    };
    let resets_at = match window.get("resets_at") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return Err(fail("window resets_at must be a string")),
    };
    Ok(Some(UsageWindow {
        label: text("label")?,
        used: number("used")?,
        limit: number("limit")?,
        unit: text("unit")?,
        resets_at,
    }))
}

fn corrupt(message: &str) -> UsageError {
    UsageError::Corrupt(message.to_owned())
}
