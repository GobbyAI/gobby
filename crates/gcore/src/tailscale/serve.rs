//! Reconcile recorded Tailscale exposure routes against this node's live state.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value};

use super::{
    READ_TIMEOUT, read_node_name, required_mapping, run_command, run_json, spawn_reader_thread,
};

const MUTATION_TIMEOUT: Duration = Duration::from_secs(15);
const MCP_PATH: &str = "/mcp";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum McpMode {
    Tailnet,
    Funnel,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExposureRoute {
    Ui { port: u16 },
    Mcp { mode: McpMode, port: u16 },
}

impl ExposureRoute {
    fn port(self) -> u16 {
        match self {
            Self::Ui { port } | Self::Mcp { port, .. } => port,
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::Ui { .. } => "/",
            Self::Mcp { .. } => MCP_PATH,
        }
    }

    fn funnel(self) -> bool {
        matches!(
            self,
            Self::Mcp {
                mode: McpMode::Funnel,
                ..
            }
        )
    }

    fn target(self, daemon_port: u16) -> String {
        let path = match self {
            Self::Ui { .. } => "",
            Self::Mcp { .. } => MCP_PATH,
        };
        format!("http://localhost:{daemon_port}{path}")
    }

    fn owns(self, target: &str, daemon_port: u16) -> bool {
        let Some((scheme, target)) = target.split_once("://") else {
            return false;
        };
        let (target, fragment) = target.split_once('#').unwrap_or((target, ""));
        let (target, query) = target.split_once('?').unwrap_or((target, ""));
        let (authority, path) = target.split_once('/').unwrap_or((target, ""));
        let Some((host, port)) = authority.split_once(':') else {
            return false;
        };
        scheme.eq_ignore_ascii_case("http")
            && (host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1")
            && port.bytes().all(|byte| byte.is_ascii_digit())
            && port.parse::<u16>().ok() == Some(daemon_port)
            && query.is_empty()
            && fragment.is_empty()
            && match self {
                Self::Ui { .. } => path.is_empty(),
                Self::Mcp { .. } => path == "mcp",
            }
    }

    fn occupied(self) -> String {
        format!(
            "the Tailscale HTTPS {} handler on port {} is owned by another proxy",
            self.path(),
            self.port(),
        )
    }
}

#[derive(Debug)]
pub struct ExposureResult {
    pub enabled: bool,
    pub changed: bool,
    pub url: Option<String>,
    pub funnel: bool,
}

#[derive(Debug, thiserror::Error)]
#[error("{reason}")]
pub struct ExposureError {
    pub route: ExposureRoute,
    reason: String,
}

/// Restore the requested routes in UI then MCP order. Disabled routes are omitted.
/// The caller owns presentation and should use a blocking worker from async code.
pub fn reconcile_exposures(
    command: &Path,
    daemon_port: u16,
    ui_port: Option<u16>,
    mcp: Option<(McpMode, u16)>,
) -> Vec<Result<ExposureResult, ExposureError>> {
    ui_port
        .map(|port| ExposureRoute::Ui { port })
        .into_iter()
        .chain(mcp.map(|(mode, port)| ExposureRoute::Mcp { mode, port }))
        .map(|route| apply_route(command, daemon_port, route, || Ok(())))
        .collect()
}

/// Apply one route and persist its intent after verification. If verification or
/// persistence fails, remove only a freshly installed handler that still matches.
pub fn apply_route(
    command: &Path,
    daemon_port: u16,
    route: ExposureRoute,
    persist: impl FnOnce() -> Result<(), String>,
) -> Result<ExposureResult, ExposureError> {
    apply(command, daemon_port, route, persist).map_err(|reason| ExposureError { route, reason })
}

fn apply(
    command: &Path,
    daemon_port: u16,
    route: ExposureRoute,
    persist: impl FnOnce() -> Result<(), String>,
) -> Result<ExposureResult, String> {
    let state = probe_serve_state(command)?;
    assert_port_usable(&state, route)?;
    if let Some(Handler::Proxy(target)) = state.handler(route) {
        if !route.owns(target, daemon_port) {
            return Err(route.occupied());
        }
        if route.funnel() && !state.funnel_ports.contains(&route.port()) {
            return Err(format!(
                "HTTPS {} on port {} is served without Funnel; run 'gobby ui mcp-unexpose' before enabling Funnel",
                route.path(),
                route.port(),
            ));
        }
        persist()?;
        return Ok(state.enabled(route, false));
    }

    mutate(command, daemon_port, route, Mutation::Apply)?;
    let verified = (|| {
        let state = probe_serve_state(command)?;
        assert_port_usable(&state, route)?;
        let installed = matches!(state.handler(route), Some(Handler::Proxy(target)) if route.owns(target, daemon_port));
        if !installed || (route.funnel() && !state.funnel_ports.contains(&route.port())) {
            return Err(format!(
                "Tailscale did not install the expected HTTPS {} handler on port {}",
                route.path(),
                route.port(),
            ));
        }
        persist()?;
        Ok(state.enabled(route, true))
    })();
    if verified.is_err() {
        best_effort_remove(command, daemon_port, route);
    }
    verified
}

/// Put `proposed` in place of the `recorded` route: `_replace_route`
/// (`src/gobby/ui_exposure.py`). The recorded route goes first and comes back when the new
/// one fails.
pub fn replace_route(
    command: &Path,
    daemon_port: u16,
    recorded: Option<ExposureRoute>,
    proposed: ExposureRoute,
    persist: impl FnOnce() -> Result<(), String>,
) -> Result<ExposureResult, ExposureError> {
    let Some(recorded) = recorded.filter(|recorded| *recorded != proposed) else {
        return apply_route(command, daemon_port, proposed, persist);
    };
    remove_route(command, daemon_port, recorded, || Ok(()))?;
    let replaced = apply_route(command, daemon_port, proposed, persist);
    if replaced.is_err() {
        best_effort_restore(command, daemon_port, recorded);
    }
    replaced
}

/// What Tailscale serves for one recorded route now.
#[derive(Debug)]
pub struct RouteStatus {
    /// The route's address, or why it is degraded.
    pub result: Result<String, String>,
    /// Whether Funnel is active on the port, when Tailscale could be read.
    pub funnel: Option<bool>,
}

/// Compare one recorded route with the live state: `_status` (`src/gobby/ui_exposure.py`).
/// Changes nothing.
pub fn route_status(command: &Path, daemon_port: u16, route: ExposureRoute) -> RouteStatus {
    let state = match probe_serve_state(command) {
        Ok(state) => state,
        Err(reason) => {
            return RouteStatus {
                result: Err(reason),
                funnel: None,
            };
        }
    };
    let (path, port) = (route.path(), route.port());
    let funnel = state.funnel_ports.contains(&port);
    let result = match state.handler(route) {
        None => Err(format!("HTTPS {path} handler is missing on port {port}")),
        Some(Handler::Proxy(target)) if route.owns(target, daemon_port) => {
            match (route.funnel(), funnel) {
                (true, false) => Err(format!("Tailscale Funnel is not active on port {port}")),
                (false, true) => Err(format!(
                    "Tailscale Funnel is active on port {port}, which must stay tailnet-only"
                )),
                _ => Ok(state.url(route)),
            }
        }
        Some(_) => Err(format!(
            "HTTPS {path} handler on port {port} points to another proxy"
        )),
    };
    RouteStatus {
        result,
        funnel: Some(funnel),
    }
}

/// Remove one owned route and persist the intent after verification. On failure,
/// try to restore the old handler if its path and port are still safe to use.
pub fn remove_route(
    command: &Path,
    daemon_port: u16,
    route: ExposureRoute,
    persist: impl FnOnce() -> Result<(), String>,
) -> Result<ExposureResult, ExposureError> {
    remove(command, daemon_port, route, persist).map_err(|reason| ExposureError { route, reason })
}

fn remove(
    command: &Path,
    daemon_port: u16,
    route: ExposureRoute,
    persist: impl FnOnce() -> Result<(), String>,
) -> Result<ExposureResult, String> {
    let state = probe_serve_state(command)?;
    let Some(Handler::Proxy(target)) = state.handler(route) else {
        persist()?;
        return Ok(disabled(false));
    };
    if !route.owns(target, daemon_port) {
        return Err(route.occupied());
    }
    mutate(command, daemon_port, route, Mutation::Remove)?;
    let verified = (|| {
        let state = probe_serve_state(command)?;
        if state.handler(route).is_some() {
            return Err(format!(
                "Tailscale did not remove the HTTPS {} handler",
                route.path()
            ));
        }
        if route.funnel()
            && state.funnel_ports.contains(&route.port())
            && state
                .handlers
                .get(&route.port())
                .is_none_or(BTreeMap::is_empty)
        {
            return Err(format!(
                "Tailscale Funnel is still active on port {}",
                route.port()
            ));
        }
        persist()?;
        Ok(disabled(true))
    })();
    if verified.is_err() {
        best_effort_restore(command, daemon_port, route);
    }
    verified
}

fn disabled(changed: bool) -> ExposureResult {
    ExposureResult {
        enabled: false,
        changed,
        url: None,
        funnel: false,
    }
}

enum Handler {
    Proxy(String),
    Opaque,
}

struct ServeState {
    dns_name: String,
    tcp: BTreeMap<u16, Value>,
    handlers: BTreeMap<u16, BTreeMap<String, Handler>>,
    funnel_ports: BTreeSet<u16>,
}

impl ServeState {
    fn handler(&self, route: ExposureRoute) -> Option<&Handler> {
        self.handlers.get(&route.port())?.get(route.path())
    }

    fn url(&self, route: ExposureRoute) -> String {
        let (name, path) = (&self.dns_name, route.path());
        match route.port() {
            443 => format!("https://{name}{path}"),
            port => format!("https://{name}:{port}{path}"),
        }
    }

    fn enabled(&self, route: ExposureRoute, changed: bool) -> ExposureResult {
        ExposureResult {
            enabled: true,
            changed,
            url: Some(self.url(route)),
            funnel: self.funnel_ports.contains(&route.port()),
        }
    }
}

fn probe_serve_state(command: &Path) -> Result<ServeState, String> {
    let dns_name = read_node_name(command, READ_TIMEOUT, &spawn_reader_thread)?;
    let config = run_json(
        command,
        &["serve", "status", "--json"],
        READ_TIMEOUT,
        &spawn_reader_thread,
    )?;
    let tcp = optional_mapping(config.get("TCP"), "TCP")?
        .into_iter()
        .flatten()
        .map(|(key, value)| Ok((port_of(key)?, value.clone())))
        .collect::<Result<_, String>>()?;
    let prefix = format!("{dns_name}:");
    let mut handlers = BTreeMap::new();
    for (host_port, config) in optional_mapping(config.get("Web"), "Web")?
        .into_iter()
        .flatten()
    {
        if !host_port.starts_with(&prefix) {
            continue;
        }
        let host = required_mapping(Some(config), &format!("Web[{host_port:?}]"))?;
        let mut port_handlers = BTreeMap::new();
        for (path, handler) in optional_mapping(host.get("Handlers"), "Handlers")?
            .into_iter()
            .flatten()
        {
            let mapping = required_mapping(Some(handler), &format!("Handlers[{path:?}]"))?;
            let handler = match mapping.get("Proxy") {
                Some(Value::String(target)) if mapping.len() == 1 => Handler::Proxy(target.clone()),
                _ => Handler::Opaque,
            };
            port_handlers.insert(path.clone(), handler);
        }
        handlers.insert(port_of(host_port)?, port_handlers);
    }
    let mut funnel_ports = BTreeSet::new();
    for (host_port, value) in optional_mapping(config.get("AllowFunnel"), "AllowFunnel")?
        .into_iter()
        .flatten()
    {
        if !host_port.starts_with(&prefix) {
            continue;
        }
        match value.as_bool() {
            Some(true) => {
                funnel_ports.insert(port_of(host_port)?);
            }
            Some(false) => {}
            None => return Err("Tailscale AllowFunnel state is malformed".into()),
        }
    }
    Ok(ServeState {
        dns_name,
        tcp,
        handlers,
        funnel_ports,
    })
}

fn optional_mapping<'a>(
    value: Option<&'a Value>,
    label: &str,
) -> Result<Option<&'a Map<String, Value>>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        _ => required_mapping(value, label).map(Some),
    }
}

fn port_of(key: &str) -> Result<u16, String> {
    let port = key.rsplit_once(':').map_or(key, |(_, port)| port);
    port.parse()
        .map_err(|_| format!("Tailscale returned a malformed port key {key:?}"))
}

fn assert_port_usable(state: &ServeState, route: ExposureRoute) -> Result<(), String> {
    let port = route.port();
    let path = route.path();
    let handlers = state.handlers.get(&port);
    if matches!(state.handler(route), Some(Handler::Opaque)) {
        return Err(format!(
            "the Tailscale HTTPS {path} handler on port {port} is not a proxy"
        ));
    }
    if let Some(tcp) = state.tcp.get(&port).filter(|value| !value.is_null()) {
        let mapping = required_mapping(Some(tcp), &format!("TCP[\"{port}\"]"))?;
        if mapping.len() != 1 || mapping.get("HTTPS") != Some(&Value::Bool(true)) {
            return Err(format!(
                "Tailscale port {port} has conflicting protocol state"
            ));
        }
    } else if handlers.is_some_and(|handlers| !handlers.is_empty()) {
        return Err(format!(
            "Tailscale handlers exist on port {port} without HTTPS state"
        ));
    }
    if route.funnel() {
        if let Some(path) = handlers
            .into_iter()
            .flat_map(BTreeMap::keys)
            .find(|path| *path != MCP_PATH)
        {
            return Err(format!(
                "Funnel port {port} would carry the non-/mcp route {path}; refusing"
            ));
        }
    } else if state.funnel_ports.contains(&port) {
        return Err(format!(
            "Tailscale Funnel is active for this node on port {port}; refusing to serve {path} there"
        ));
    }
    Ok(())
}

enum Mutation {
    Apply,
    Remove,
}

fn mutate(
    command: &Path,
    daemon_port: u16,
    route: ExposureRoute,
    mutation: Mutation,
) -> Result<(), String> {
    if std::env::var_os("GOBBY_TEST_PROTECT").is_some_and(|value| {
        let value = value.to_string_lossy();
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "no" | "off"
        )
    }) {
        return Err("Tailscale mutation blocked by GOBBY_TEST_PROTECT".into());
    }
    let mut arguments = if route.funnel() {
        vec!["funnel"]
    } else {
        vec!["serve", "--yes"]
    };
    let port = format!("--https={}", route.port());
    let path = format!("--set-path={}", route.path());
    let target = route.target(daemon_port);
    if matches!(mutation, Mutation::Apply) {
        arguments.extend(["--bg", &port, &path, &target]);
    } else {
        arguments.extend([port.as_str(), path.as_str(), "off"]);
    }
    run_command(command, &arguments, MUTATION_TIMEOUT, &spawn_reader_thread).map(drop)
}

fn best_effort_remove(command: &Path, daemon_port: u16, route: ExposureRoute) {
    if let Ok(state) = probe_serve_state(command)
        && matches!(state.handler(route), Some(Handler::Proxy(target)) if route.owns(target, daemon_port))
    {
        let _ = mutate(command, daemon_port, route, Mutation::Remove);
    }
}

fn best_effort_restore(command: &Path, daemon_port: u16, route: ExposureRoute) {
    if let Ok(state) = probe_serve_state(command)
        && state.handler(route).is_none()
        && assert_port_usable(&state, route).is_ok()
    {
        let _ = mutate(command, daemon_port, route, Mutation::Apply);
    }
}
