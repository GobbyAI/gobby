//! UI settings read from the active configuration values, and the host, mode and LAN
//! exposure rules every UI path derives from them.
//!
//! The values map carries flat dotted keys (`ui.enabled`, `ui.mode`, `ui.host`,
//! `ui.web_dir`, `ui_exposure.mode`). `bind_host` is not a configuration key; it comes
//! from bootstrap.yaml, so the functions that need it take it as an argument.

use std::path::Path;

use serde_json::{Map, Value};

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
        unimplemented!("UiSettings::from_values over {} keys", values.len())
    }
}

impl UiMode {
    /// Resolve the configured mode, given the source web directory the UI would run
    /// from (one holding `package.json`), if any was found.
    pub fn effective(self, source_web_dir: Option<&Path>) -> EffectiveUiMode {
        unimplemented!("UiMode::effective({self:?}, {source_web_dir:?})")
    }
}

/// The host the dev UI server listens on: a `localhost` UI follows a non-loopback
/// daemon bind.
pub fn effective_ui_host<'a>(ui_host: &'a str, bind_host: &'a str) -> &'a str {
    unimplemented!("effective_ui_host({ui_host:?}, {bind_host:?})")
}

/// Whether a bind host is unambiguously local-only: the reserved `localhost` name or a
/// numeric loopback address, with no hostname resolution.
pub fn is_loopback_bind_host(host: &str) -> bool {
    unimplemented!("is_loopback_bind_host({host:?})")
}

/// Whether the dev UI listens on a non-loopback host, so every LAN browser reaches the
/// daemon through it from loopback. Reads configuration only.
pub fn lan_dev_ui(settings: &UiSettings, bind_host: &str) -> bool {
    unimplemented!("lan_dev_ui({settings:?}, {bind_host:?})")
}
