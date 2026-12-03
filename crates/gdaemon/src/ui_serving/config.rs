//! UI settings read from the active configuration values, and the host, mode and LAN
//! exposure rules every UI path derives from them.
//!
//! The values map carries flat dotted keys (`ui.enabled`, `ui.mode`, `ui.host`,
//! `ui.web_dir`, `ui_exposure.mode`). `bind_host` is not a configuration key; it comes
//! from bootstrap.yaml, so the functions that need it take it as an argument.

use std::net::{IpAddr, Ipv6Addr};
use std::path::Path;

use serde_json::{Map, Value};

use crate::casefold::casefold;

/// The configured UI mode, `ui.mode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiMode {
    Auto,
    Production,
    Dev,
}

/// The mode the UI runs in once `auto` is resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EffectiveUiMode {
    Dev,
    Production,
}

/// `ui_exposure.mode`: whether the UI is served on this node's tailnet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiExposureMode {
    Off,
    Tailnet,
}

/// The UI settings of one configuration epoch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiSettings {
    /// `ui.enabled`.
    pub enabled: bool,
    /// `ui.mode`.
    pub mode: UiMode,
    /// `ui.host`, the host the dev server listens on before `effective_ui_host`.
    pub host: String,
    /// `ui.web_dir` as configured; an empty value reads as unset.
    pub web_dir: Option<String>,
    /// `ui_exposure.mode`.
    pub exposure: UiExposureMode,
}

impl UiSettings {
    /// The settings the active values name, with Python's defaults for absent keys.
    pub fn from_values(values: &Map<String, Value>) -> Self {
        let text = |key: &str| values.get(key).and_then(Value::as_str);
        // `resolve_ui_mode` (`src/gobby/cli/ui_mode.py:31-51`) treats every value other
        // than `dev` and `production` as `auto`.
        let mode = match text("ui.mode") {
            Some("dev") => UiMode::Dev,
            Some("production") => UiMode::Production,
            _ => UiMode::Auto,
        };
        let exposure = match text("ui_exposure.mode") {
            Some("tailnet") => UiExposureMode::Tailnet,
            _ => UiExposureMode::Off,
        };
        Self {
            enabled: values.get("ui.enabled").and_then(Value::as_bool) == Some(true),
            mode,
            host: text("ui.host").unwrap_or("localhost").to_owned(),
            web_dir: text("ui.web_dir")
                .filter(|dir| !dir.is_empty())
                .map(str::to_owned),
            exposure,
        }
    }
}

impl UiMode {
    /// Resolve the configured mode, given the source web directory the UI would run
    /// from (one holding `package.json`), if any was found.
    pub fn effective(self, source_web_dir: Option<&Path>) -> EffectiveUiMode {
        match (self, source_web_dir) {
            (UiMode::Dev, _) | (UiMode::Auto, Some(_)) => EffectiveUiMode::Dev,
            (UiMode::Production, _) | (UiMode::Auto, None) => EffectiveUiMode::Production,
        }
    }
}

/// The host the dev UI server listens on: a `localhost` UI follows a non-loopback
/// daemon bind.
pub fn effective_ui_host<'a>(ui_host: &'a str, bind_host: &'a str) -> &'a str {
    if ui_host == "localhost" && !is_loopback_bind_host(bind_host) {
        bind_host
    } else {
        ui_host
    }
}

/// Whether a bind host is unambiguously local-only: the reserved `localhost` name or a
/// numeric loopback address, with no hostname resolution.
pub fn is_loopback_bind_host(host: &str) -> bool {
    let folded = casefold(host);
    let normalized = folded.strip_suffix('.').unwrap_or(&folded);
    normalized == "localhost" || is_loopback_address(normalized)
}

/// Python's `ipaddress.ip_address(text).is_loopback`, where text that is no address is not.
///
/// An IPv6 address may carry a `%` scope suffix, accepted as Python's
/// `IPv6Address._split_scope_id` accepts it: split at the first `%`, with a non-empty
/// scope holding no further `%`. Python refuses a `/` anywhere in the text, so a scope
/// holds none either, and is otherwise unchecked. An IPv4 address takes no scope.
pub(crate) fn is_loopback_address(text: &str) -> bool {
    if let Some((address, scope)) = text.split_once('%') {
        if scope.is_empty() || scope.contains(['%', '/']) {
            return false;
        }
        return address.parse::<Ipv6Addr>().is_ok_and(is_loopback_v6);
    }
    match text.parse::<IpAddr>() {
        Ok(IpAddr::V4(address)) => address.is_loopback(),
        Ok(IpAddr::V6(address)) => is_loopback_v6(address),
        Err(_) => false,
    }
}

fn is_loopback_v6(address: Ipv6Addr) -> bool {
    address.is_loopback() || address.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
}

/// Whether the dev UI listens on a non-loopback host, so every LAN browser reaches the
/// daemon through it from loopback. Reads configuration only.
pub fn lan_dev_ui(settings: &UiSettings, bind_host: &str) -> bool {
    !is_loopback_bind_host(effective_ui_host(&settings.host, bind_host))
}
