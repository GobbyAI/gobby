//! The seams a capacity refresh reads: usage reporters, provider support, and the clock.

use std::fmt::Write as _;

use gobby_core::indexing::content_hash;
use gobby_core::route_family::BoxFut;
use serde_json::json;

use super::components::{
    ComponentState, QuotaComponent, QuotaObservation, UsageWindow, component_key,
};
use super::instant::Instant;

/// A successful reading from one provider usage reporter.
#[derive(Clone, Debug)]
pub struct UsageReport {
    pub provider: String,
    pub observed_at: Instant,
    pub supported: bool,
    pub windows: Vec<UsageWindow>,
}

/// A typed transient failure to refresh an otherwise supported provider.
#[derive(Clone, Debug)]
pub struct TransientFailure {
    pub code: String,
    pub reason: String,
}

/// An automation-safe source of one provider's current usage capacity.
pub trait UsageReporter: Send + Sync {
    fn report(&self) -> BoxFut<'_, Result<UsageReport, TransientFailure>>;
}

/// Whether the installed provider supports usage reads, and its version.
#[derive(Clone, Debug)]
pub struct SupportRecord {
    pub installed_version: Option<String>,
    pub supported: bool,
    pub reason: String,
}

/// Resolves one provider's support before each refresh.
pub trait SupportResolver: Send + Sync {
    fn resolve(&self) -> BoxFut<'_, SupportRecord>;
}

/// The service clock.
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

/// The wall clock.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Python's `normalize_reporter_snapshot`: one provider-wide numeric component per window,
/// its occurrence the SHA-256 of the reading's canonical JSON.
pub fn normalize_report(report: &UsageReport, source_version: String) -> QuotaObservation {
    let observed_at = report.observed_at.to_string();
    let components = report
        .windows
        .iter()
        .map(|window| {
            // Keys in sorted order, so the bytes match Python's `json.dumps(sort_keys=True)`.
            let reading = json!({
                "observed_at": observed_at,
                "provider": report.provider,
                "window": {
                    "label": window.label,
                    "limit": window.limit,
                    "resets_at": window.resets_at,
                    "unit": window.unit,
                    "used": window.used,
                },
            });
            QuotaComponent {
                key: component_key(
                    &report.provider,
                    "provider",
                    &window.label,
                    &format!("window:{}", window.unit),
                ),
                provider: report.provider.clone(),
                limit_id: window.label.clone(),
                scope: "provider".to_owned(),
                scope_known: true,
                state: if window.is_exhausted() {
                    ComponentState::Exhausted
                } else {
                    ComponentState::Available
                },
                source_observed_at: report.observed_at,
                occurrence: content_hash(ascii_json(&reading.to_string()).as_bytes()),
                resets_at: window.resets_at.as_deref().and_then(Instant::parse),
                window: Some(window.clone()),
                verified_recovery: false,
                metadata: serde_json::Map::new(),
            }
        })
        .collect();
    QuotaObservation {
        provider: report.provider.clone(),
        components,
        source_version,
    }
}

/// Python's default `ensure_ascii`: every non-ASCII character as `\uXXXX` escapes.
fn ascii_json(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_ascii() {
            escaped.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                let _ = write!(escaped, "\\u{unit:04x}");
            }
        }
    }
    escaped
}
