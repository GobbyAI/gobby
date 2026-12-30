use std::fmt::Write as _;

use chrono::{DateTime, Local};
use gobby_core::dependencies::{DependencyReport, DependencyState, DependencyStatus};
use serde_json::Value;

use super::super::operator::escape_terminal_text;
use super::{
    probe::Runtime,
    versions::{LocalEmbeddings, OllamaStatus, Versions},
};

const RULE: &str = "======================================================================";
const LIVE_SESSIONS: [&str; 8] = [
    "active",
    "paused",
    "waiting",
    "idle",
    "interrupted",
    "awaiting_input",
    "awaiting_approval",
    "awaiting_handoff",
];
const BM25_CHECK: &str = "gobby postgres status";
const STARTING_GRACE_SECONDS: f64 = 120.0;
const DEPENDENCIES: [(&str, &str, bool); 6] = [
    ("git", "git", false),
    ("node", "node", false),
    ("srt", "SRT", true),
    ("ocr", "OCR", true),
    ("impeccable", "Impeccable", true),
    ("docker_compose", "Docker Compose", false),
];

pub(super) fn minimal(status: &str) -> String {
    format!(
        "{RULE}\nGOBBY DAEMON STATUS\n{RULE}\n\nRuntime:\n  Status:           {status}\n\n{RULE}\n"
    )
}

pub(super) fn dashboard(
    runtime: &Runtime,
    hub: Result<&Value, &str>,
    deps: Option<&DependencyReport>,
    versions: &Versions,
) -> String {
    let mut output = format!("{RULE}\nGOBBY DAEMON STATUS\n{RULE}\n\n");
    let hub_data = hub.unwrap_or(&Value::Null);
    // An exit-zero status-read can still report that the initial hub snapshot failed.
    // Keep independent sections (including the local SRT result) from the same reply.
    let hub_failure = hub.err().or_else(|| {
        hub_data["postgres"]["error"]
            .is_object()
            .then_some("native hub snapshot unavailable")
    });
    let mut dependency_issues = Vec::new();
    if let Some(deps) = deps {
        for (name, label, managed) in DEPENDENCIES {
            if let Some(record) = deps
                .required
                .get(name)
                .filter(|record| record.state != DependencyState::Healthy)
            {
                let detail = dependency_detail(record, managed);
                dependency_issues.push(format!("Required dependency {label}: {detail}"));
            }
        }
    }
    if let Some(reason) = hub_failure {
        dependency_issues.push(format!("Dependency status collection failed: {reason}"));
    }
    let starting = runtime.running
        && runtime.listener_verified
        && runtime.control_plane_error.is_some()
        && dependency_issues.is_empty()
        && runtime
            .uptime_seconds
            .is_some_and(|seconds| seconds < STARTING_GRACE_SECONDS);
    runtime_section(
        &mut output,
        runtime,
        !dependency_issues.is_empty(),
        starting,
    );
    network(&mut output, runtime);
    versions_section(&mut output, versions);
    git_hooks(&mut output, &hub_data["git_hooks"]);
    services(
        &mut output,
        &runtime.data,
        hub_data,
        deps,
        &versions.embeddings,
    );
    schema(&mut output, &hub_data["schema"]);
    dependencies(&mut output, deps, hub_failure);
    if runtime.running {
        active_work(&mut output, &runtime.data);
    }
    health_issues(
        &mut output,
        runtime,
        hub_data,
        deps,
        dependency_issues,
        starting,
    );
    let _ = writeln!(output, "{RULE}");
    exposures(&mut output, &hub_data["exposures"]);
    output
}

fn row(output: &mut String, label: &str, detail: &str) {
    let _ = writeln!(output, "  {label:18}{}", escape_terminal_text(detail));
}

fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn enabled(value: &Value) -> bool {
    value.as_bool() == Some(true)
}

fn entries(value: &Value) -> impl Iterator<Item = (&String, &Value)> {
    value.as_object().into_iter().flatten()
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn runtime_section(output: &mut String, runtime: &Runtime, unhealthy: bool, starting: bool) {
    output.push_str("Runtime:\n");
    let data = &runtime.data;
    let pid = data["process"]["pid"]
        .as_u64()
        .or_else(|| data["daemon"]["pid"].as_u64())
        .or(runtime.pid);
    let unavailable = runtime.control_plane_error.is_some();
    let degraded = unavailable || unhealthy || data["status"].as_str() == Some("degraded");
    let status = match (runtime.running, starting, degraded, pid, unavailable) {
        (false, ..) => "Stopped".into(),
        (true, true, _, Some(pid), _) => format!("Starting (PID: {pid})"),
        (true, true, _, None, _) => "Starting".into(),
        (true, false, true, Some(pid), true) => format!("Degraded (PID: {pid}; HTTP unavailable)"),
        (true, false, true, Some(pid), false) => format!("Degraded (PID: {pid})"),
        (true, false, true, None, _) => "Degraded".into(),
        (true, false, false, Some(pid), _) => format!("Running (PID: {pid})"),
        (true, false, false, None, _) => "Running".into(),
    };
    row(output, "Status:", &status);
    if runtime.running {
        if let Some(seconds) = data["server"]["uptime_seconds"]
            .as_f64()
            .filter(|value| *value >= 0.0)
            .or(runtime.uptime_seconds)
        {
            row(output, "Uptime:", &uptime(seconds as u64));
        }
        let mut process = Vec::new();
        if let Some(memory) = data["process"]["memory_rss_mb"].as_f64() {
            process.push(format!("{memory:.1} MB"));
        }
        if let Some(cpu) = data["process"]["cpu_percent"].as_f64() {
            process.push(format!("CPU: {cpu:.1}%"));
        }
        if !process.is_empty() {
            row(output, "Memory:", &process.join(" | "));
        }
        if let Some(count) = data["fd_usage"]["current"].as_u64() {
            let limit = data["fd_usage"]["soft_limit"]
                .as_u64()
                .map_or_else(|| "?".into(), |value| value.to_string());
            row(output, "File descriptors:", &format!("{count} / {limit}"));
        }
        if let Some(size) = data["db_size_bytes"].as_u64() {
            row(output, "Database:", &format_bytes(size));
        }
        if let Some(shutdown) = text(&data["last_shutdown"]) {
            row(output, "Last shutdown:", shutdown);
        }
    }
    output.push('\n');
}

fn uptime(seconds: u64) -> String {
    let mut parts = Vec::new();
    for (value, unit) in [
        (seconds / 3600, "h"),
        (seconds / 60 % 60, "m"),
        (seconds % 60, "s"),
    ] {
        if value > 0 || (parts.is_empty() && unit == "s") {
            parts.push(format!("{value}{unit}"));
        }
    }
    parts.join(" ")
}

fn format_bytes(bytes: u64) -> String {
    for (threshold, unit) in [(1 << 30, "GB"), (1 << 20, "MB"), (1 << 10, "KB")] {
        if bytes >= threshold {
            return format!("{:.1} {unit}", bytes as f64 / threshold as f64);
        }
    }
    format!("{bytes} B")
}

fn network(output: &mut String, runtime: &Runtime) {
    if !runtime.running {
        return;
    }
    let Some(port) = runtime.http_port else {
        return;
    };
    output.push_str("Network:\n");
    row(output, "HTTP:", &format!("localhost:{port}"));
    if let Some(websocket) = runtime.data["server"]["websocket_port"].as_u64() {
        row(output, "WebSocket:", &format!("localhost:{websocket}"));
    }
    if enabled(&runtime.data["ui"]["enabled"]) {
        let mut detail = format!("http://localhost:{port}/");
        if let Some(mode) = text(&runtime.data["ui"]["mode"]) {
            let _ = write!(detail, " ({mode})");
        }
        row(output, "Web UI:", &detail);
    }
    output.push('\n');
}

fn versions_section(output: &mut String, versions: &Versions) {
    output.push_str("Gobby:\n");
    row(
        output,
        "gobby:",
        concat!("native client ", env!("CARGO_PKG_VERSION")),
    );
    for (name, detail) in &versions.managed {
        row(output, &format!("{name}:"), detail);
    }
    output.push_str("\nCoding CLIs:\n");
    for (label, detail) in &versions.coding {
        row(output, &format!("{label}:"), detail);
    }
    output.push('\n');
}

fn git_hooks(output: &mut String, report: &Value) {
    let mut rows: Vec<_> = entries(report)
        .filter(|(_, value)| value.is_array())
        .collect();
    if rows.is_empty() {
        return;
    }
    rows.sort_unstable_by_key(|(root, _)| *root);
    output.push_str("Git hooks:\n");
    for (root, hooks) in rows {
        let names = items(hooks).filter_map(text).collect::<Vec<_>>().join(", ");
        let root = escape_terminal_text(root);
        let names = escape_terminal_text(&names);
        let _ = writeln!(output, "  {root}\n    stale sections: {names} (run 'gobby install git-hooks' in that checkout)");
    }
    output.push('\n');
}

fn services(
    output: &mut String,
    data: &Value,
    hub: &Value,
    deps: Option<&DependencyReport>,
    embeddings: &LocalEmbeddings,
) {
    let mut section = String::new();
    if let Some(deps) = deps {
        let docker = &deps.services.docker;
        let mut detail = dependency_detail(docker, false);
        if docker.state == DependencyState::Healthy {
            detail.push_str(if deps.services.docker_running {
                " (running)"
            } else {
                " (stopped)"
            });
        }
        row(&mut section, "Docker Engine:", &detail);
        row(
            &mut section,
            "Docker Compose:",
            &dependency_detail(&deps.services.docker_compose, false),
        );
    }
    if let Some(detail) = postgres(&data["postgres"], &hub["postgres"]) {
        row(&mut section, "PostgreSQL:", &detail);
    }
    let qdrant = prefer_hub(&hub["qdrant"], &data["memory"]["qdrant"]);
    if enabled(&qdrant["configured"])
        || enabled(&qdrant["installed"])
        || text(&qdrant["url"]).is_some()
    {
        row(
            &mut section,
            "Qdrant:",
            if enabled(&qdrant["healthy"]) {
                "healthy"
            } else {
                "unhealthy"
            },
        );
    }
    let falkor = prefer_hub(&hub["falkordb"], &data["memory"]["falkordb"]);
    if enabled(&falkor["configured"]) || enabled(&falkor["installed"]) {
        let status = match (
            enabled(&falkor["healthy"]),
            enabled(&falkor["installed"]),
            enabled(&falkor["configured"]),
        ) {
            (true, _, _) => "healthy",
            (false, true, true) => "not responding",
            (false, true, false) => "installed, not configured",
            _ => "not installed",
        };
        let detail =
            text(&falkor["url"]).map_or_else(|| status.into(), |url| format!("{status} ({url})"));
        row(&mut section, "FalkorDB:", &detail);
    }
    if let Some(detail) = embedding_detail(&hub["embedding_provider"], embeddings) {
        row(&mut section, "Embeddings:", &detail);
    }
    generation(&mut section, &data["generation_endpoints"]);
    let automation = &data["system_services"]["automation_loop"];
    if automation.is_object() {
        let state = match (
            automation["enabled"].as_bool(),
            enabled(&automation["running"]),
        ) {
            (Some(false), _) => "disabled",
            (_, true) => "running",
            _ => "stopped",
        };
        let detail = automation["interval_seconds"].as_f64().map_or_else(
            || state.into(),
            |interval| format!("{state} (every {interval}s)"),
        );
        row(&mut section, "Automation:", &detail);
    }
    if !section.is_empty() {
        let _ = writeln!(output, "Services:\n{section}");
    }
}

fn embedding_detail(report: &Value, local: &LocalEmbeddings) -> Option<String> {
    let detail = match text(&report["provider"]) {
        Some("ollama") => ollama_detail(local.ollama.as_ref()),
        Some("lmstudio") => lmstudio_detail(local.lmstudio),
        Some("none") => "disabled".into(),
        Some("openai") => "OpenAI".into(),
        Some("vllm") => "vLLM".into(),
        Some("openai-compatible") => "OpenAI-compatible endpoint".into(),
        Some(other) => other.into(),
        None if report["error"].is_object() => "degraded (status unavailable)".into(),
        None if local.ollama.as_ref().is_some_and(|status| status.running) => {
            ollama_detail(local.ollama.as_ref())
        }
        None if local.lmstudio == Some(true) => lmstudio_detail(local.lmstudio),
        None if local.ollama.is_some() => ollama_detail(local.ollama.as_ref()),
        None if local.lmstudio.is_some() => lmstudio_detail(local.lmstudio),
        None => return None,
    };
    Some(detail)
}

fn ollama_detail(status: Option<&OllamaStatus>) -> String {
    match status {
        Some(status) if status.running => status.version.as_ref().map_or_else(
            || "Ollama (running)".into(),
            |version| format!("Ollama (v{version})"),
        ),
        Some(_) => "Ollama (stopped)".into(),
        None => "Ollama".into(),
    }
}

fn lmstudio_detail(running: Option<bool>) -> String {
    match running {
        Some(true) => "LM Studio (running)".into(),
        Some(false) => "LM Studio (stopped)".into(),
        None => "LM Studio".into(),
    }
}

fn prefer_hub<'a>(hub: &'a Value, api: &'a Value) -> &'a Value {
    if hub.is_object() && hub["error"].is_null() {
        hub
    } else {
        api
    }
}

fn postgres(api: &Value, hub: &Value) -> Option<String> {
    let host = text(&hub["host"]).or_else(|| text(&api["dsn_host"]));
    let database = text(&hub["database"]).or_else(|| text(&api["dsn_db"]));
    let address = match (host, database) {
        (Some(host), Some(database)) => Some(format!("{host}/{database}")),
        (Some(value), None) | (None, Some(value)) => Some(value.into()),
        _ => None,
    };
    if !api.is_object() {
        if let Some(error) = hub.get("error").filter(|error| !error.is_null()) {
            return Some(format!("unavailable ({})", failure_reason(error)));
        }
        return address.map(|address| format!("healthy ({address})"));
    }
    if api["status"].as_str() == Some("unknown") {
        return Some("status unknown (collector unavailable)".into());
    }
    let mode = text(&api["mode"]).unwrap_or("unknown");
    if api["available"].as_bool() == Some(false) {
        let reason = postgres_reason(api, hub);
        return Some(format!("unavailable ({mode}; {reason})"));
    }
    let mut details = vec![mode.to_owned()];
    details.extend(address);
    if let Some(extensions) = api["extensions"]
        .as_object()
        .filter(|extensions| !extensions.is_empty())
    {
        let missing: Vec<_> = ["pg_search", "pgaudit", "pgcrypto"]
            .into_iter()
            .filter(|name| extensions.get(*name).is_some_and(|value| !enabled(value)))
            .collect();
        details.push(if missing.is_empty() {
            "extensions ok".into()
        } else {
            format!("missing {}", missing.join(", "))
        });
    }
    let index = &api["code_index"];
    if index.is_object() {
        let detail = if !enabled(&index["healthy"]) {
            format!("BM25 degraded, run {BM25_CHECK}")
        } else if let Some(verified) = text(&index["verification"]["verified_at"]) {
            let time = DateTime::parse_from_rfc3339(verified).map_or_else(
                |_| verified.to_owned(),
                |time| time.with_timezone(&Local).format("%H:%M").to_string(),
            );
            format!("BM25 verified at startup {time}, full check: {BM25_CHECK}")
        } else {
            format!("BM25 present, unverified since start, full check: {BM25_CHECK}")
        };
        details.push(detail);
    }
    let state = if enabled(&api["healthy"]) {
        "healthy"
    } else {
        "unhealthy"
    };
    Some(format!("{state} ({})", details.join("; ")))
}

fn postgres_reason(api: &Value, hub: &Value) -> &'static str {
    failure_reason(
        api.get("error")
            .filter(|error| !error.is_null())
            .unwrap_or(&hub["error"]),
    )
}

fn failure_reason(error: &Value) -> &'static str {
    if let Some(class) = error
        .get("class")
        .or_else(|| error.get("code"))
        .and_then(Value::as_str)
    {
        return match class {
            "hub_unavailable" | "connection_refused" | "not_reachable" => "not reachable",
            "status_timed_out" | "timed_out" | "timeout" => "timed out",
            "sign_in_refused" | "unauthorized" | "authentication_failed" => "sign-in refused",
            "invalid_response" | "invalid_answer" => "bad answer",
            "not_configured" | "invalid_config" | "secret_unavailable" => "not configured",
            _ => "other failure",
        };
    }
    let raw = error.as_str().unwrap_or_default().trim();
    if raw.ends_with(" does not define database_url") {
        return "not configured";
    }
    let detail: String = raw.chars().take(128).collect();
    let detail = detail.to_ascii_lowercase();
    let detail = detail.strip_prefix("error: ").unwrap_or(&detail);
    let prefixes: &[(&str, &[&str])] = &[
        (
            "not reachable",
            &[
                "connection refused",
                "connection failed",
                "could not connect",
                "not reachable",
                "network is unreachable",
                "postgresql status connection unavailable",
            ],
        ),
        (
            "timed out",
            &["timed out", "timeout", "connection timed out"],
        ),
        (
            "sign-in refused",
            &[
                "sign-in refused",
                "not logged in",
                "authentication failed",
                "password authentication failed",
                "unauthorized",
            ],
        ),
        (
            "bad answer",
            &[
                "invalid response",
                "invalid answer",
                "bad answer",
                "invalid json",
                "malformed response",
            ],
        ),
        (
            "not configured",
            &["not configured", "no database url", "missing configuration"],
        ),
    ];
    prefixes
        .iter()
        .find(|(_, codes)| codes.iter().any(|prefix| detail.starts_with(*prefix)))
        .map_or("other failure", |(reason, _)| *reason)
}

fn generation(output: &mut String, endpoints: &Value) {
    for (index, endpoint) in items(endpoints)
        .filter(|value| value.is_object())
        .enumerate()
    {
        let name = text(&endpoint["name"]).unwrap_or("endpoint");
        let identity = text(&endpoint["provider_label"])
            .map_or_else(|| name.into(), |label| format!("{name} ({label})"));
        let origin = text(&endpoint["api_base"])
            .unwrap_or_default()
            .trim_end_matches('/');
        let origin = origin.strip_suffix("/v1").unwrap_or(origin);
        let state = if enabled(&endpoint["healthy"]) {
            let served = text(&endpoint["served_model"])
                .or_else(|| text(&endpoint["model"]))
                .unwrap_or("unknown model");
            format!("healthy, {served}")
        } else {
            let error = text(&endpoint["error"]).unwrap_or("unknown error");
            if error == "probe pending" {
                "pending (probe pending)".into()
            } else {
                let detail = if error.chars().count() > 80 {
                    format!("{}...", error.chars().take(77).collect::<String>())
                } else {
                    error.into()
                };
                format!("unreachable ({detail})")
            }
        };
        let detail = if origin.is_empty() {
            format!("{identity} — {state}")
        } else {
            format!("{identity} {origin} — {state}")
        };
        row(output, if index == 0 { "Generation:" } else { "" }, &detail);
    }
}

fn schema(output: &mut String, value: &Value) {
    let installed = value["expected_head"].as_i64();
    let live = value["database_head"].as_i64();
    if installed.is_none() && live.is_none() {
        return;
    }
    let display = |version: Option<i64>| {
        version.map_or_else(|| "unreadable".into(), |version| format!("v{version}"))
    };
    let divergence = if installed
        .zip(live)
        .is_some_and(|(installed, live)| installed != live)
    {
        " — DIVERGED"
    } else {
        ""
    };
    output.push_str("Schema:\n");
    row(
        output,
        "Heads:",
        &format!(
            "installed gdaemon {} · live hub {}{divergence}",
            display(installed),
            display(live)
        ),
    );
    output.push('\n');
}

fn dependencies(output: &mut String, report: Option<&DependencyReport>, hub_failure: Option<&str>) {
    if report.is_some() || hub_failure.is_some() {
        output.push_str("Required Dependencies:\n");
        if let Some(report) = report {
            for &(name, label, managed) in &DEPENDENCIES[..5] {
                if let Some(record) = report.required.get(name) {
                    row(
                        output,
                        &format!("{label}:"),
                        &dependency_detail(record, managed),
                    );
                }
            }
        }
        if hub_failure.is_some() {
            row(output, "status:", "invalid");
        }
        output.push('\n');
    }
    if let Some(report) = report.filter(|report| !report.optional.is_empty()) {
        output.push_str("Optional Dependencies:\n");
        for (name, record) in &report.optional {
            row(
                output,
                &format!("{name}:"),
                &dependency_detail(record, false),
            );
        }
        output.push('\n');
    }
}

fn dependency_detail(record: &DependencyStatus, managed: bool) -> String {
    let version = record.installed_version.as_deref();
    let minimum = record.minimum_version.as_deref();
    let expected = record.expected_version.as_deref();
    if record.state == DependencyState::Healthy {
        let value = version.unwrap_or("verified");
        return match (managed, minimum, expected) {
            (true, _, _) => format!("{value} (managed, verified)"),
            (_, Some(minimum), _) => format!("{value} (min: {minimum})"),
            (_, _, Some(expected)) => format!("{value} (expected: {expected})"),
            _ => value.into(),
        };
    }
    let state = match record.state {
        DependencyState::Missing => "missing",
        DependencyState::Outdated => "outdated",
        DependencyState::Invalid | DependencyState::Healthy => "invalid",
        DependencyState::TimedOut => "timed_out",
        DependencyState::Unavailable => "unavailable",
    };
    let details = [
        ("detected", version),
        ("min", minimum),
        ("expected", expected),
    ]
    .into_iter()
    .filter_map(|(label, value)| value.map(|value| format!("{label}: {value}")))
    .collect::<Vec<_>>();
    if details.is_empty() {
        state.into()
    } else {
        format!("{state} ({})", details.join("; "))
    }
}

fn active_work(output: &mut String, data: &Value) {
    let mut section = String::new();
    let sessions = counts(&data["sessions"], &LIVE_SESSIONS);
    if !sessions.is_empty() {
        row(&mut section, "Sessions:", &sessions);
    }
    let agents = counts(&data["agents"], &["running"]);
    if !agents.is_empty() {
        row(&mut section, "Agents:", &agents);
    }
    let pipelines = counts(&data["pipelines"], &["running", "waiting_approval"]);
    if !pipelines.is_empty() {
        row(&mut section, "Pipelines:", &pipelines);
    }
    if !section.is_empty() {
        let _ = writeln!(output, "Active Work:\n{section}");
    }
}

fn counts(data: &Value, names: &[&str]) -> String {
    names
        .iter()
        .filter_map(|&name| {
            let count = data[name].as_u64().filter(|count| *count > 0)?;
            Some(format!("{count} {}", name.replace('_', " ")))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn health_issues(
    output: &mut String,
    runtime: &Runtime,
    hub: &Value,
    deps: Option<&DependencyReport>,
    dependency_issues: Vec<String>,
    starting: bool,
) {
    let mut issues = Vec::new();
    if let Some(detail) = runtime.control_plane_error.as_ref().filter(|_| !starting) {
        issues.push(format!("Daemon control plane: {detail}"));
    }
    if let Some(detail) = &runtime.status_details_error {
        issues.push(format!("Status details: {detail}"));
    }
    issues.extend(dependency_issues);
    if let Some(deps) = deps.filter(|deps| !deps.timed_out.is_empty()) {
        issues.push(format!(
            "Status probes timed out: {}",
            deps.timed_out.join(", ")
        ));
    }
    let data = &runtime.data;
    for service in items(&data["degraded_services"]).filter_map(text) {
        issues.push(format!("Degraded service: {service}"));
    }
    let hook_runtime = &data["hook_runtime"];
    if let Some(state) =
        text(&hook_runtime["state"]).filter(|state| !matches!(*state, "absent" | "compatible"))
    {
        let mut issue = format!("Hook runtime: {state}");
        if let Some(detail) = text(&hook_runtime["detail"]) {
            let _ = write!(issue, " — {detail}");
        }
        issues.push(issue);
    }
    for mismatch in items(&hub["config_mismatches"]) {
        if let (Some(subsystem), Some(error)) =
            (text(&mismatch["subsystem"]), text(&mismatch["error"]))
        {
            issues.push(format!("{subsystem}: {error}"));
        }
    }
    for (section, label) in [
        ("schema", "Schema"),
        ("git_hooks", "Git hooks"),
        ("embedding_provider", "Embeddings"),
        ("config_mismatches", "Configuration"),
        ("postgres", "PostgreSQL"),
        ("qdrant", "Qdrant"),
        ("falkordb", "FalkorDB"),
    ] {
        if hub[section]["error"].is_object() {
            issues.push(format!("{label}: status unavailable"));
        }
    }
    for (name, server) in
        entries(&data["mcp_servers"]).filter(|(_, server)| !enabled(&server["internal"]))
    {
        let error =
            text(&server["last_error"]).map_or_else(String::new, |error| format!(": {error}"));
        if let Some(health) =
            text(&server["health"]).filter(|health| !matches!(*health, "healthy" | "unknown"))
        {
            issues.push(format!("MCP: {name} — {health}{error}"));
        } else if let Some(count) = server["consecutive_failures"]
            .as_u64()
            .filter(|count| *count > 0)
        {
            issues.push(format!("MCP: {name} — {count} consecutive failures{error}"));
        }
    }
    for (name, models) in entries(&data["provider_models"]) {
        let reason = failure_reason(&models["error"]);
        match models["source"].as_str() {
            Some("cache") => {
                issues.push(format!("Provider models: {name} — using cache ({reason})"))
            }
            Some("failed") => issues.push(format!("Provider models: {name} — {reason}")),
            _ => {}
        }
    }
    let postgres = &data["postgres"];
    if postgres["status"].as_str() == Some("unknown") {
        issues.push("PostgreSQL: status unknown (collector unavailable)".into());
    } else if postgres["available"].as_bool() == Some(false)
        || (!postgres.is_object() && hub["postgres"]["error"].is_object())
    {
        let reason = postgres_reason(postgres, &hub["postgres"]);
        issues.push(format!("PostgreSQL: {reason}"));
    } else if postgres["healthy"].as_bool() == Some(false) {
        issues.push("PostgreSQL: unhealthy".into());
    } else if postgres["code_index"]["healthy"].as_bool() == Some(false) {
        issues.push(format!("PostgreSQL: code index degraded, run {BM25_CHECK}"));
    }
    if !issues.is_empty() {
        output.push_str("Health Issues:\n");
        for issue in issues {
            let _ = writeln!(output, "  ! {}", escape_terminal_text(&issue));
        }
        output.push('\n');
    }
}

fn exposures(output: &mut String, value: &Value) {
    if value["error"].is_object() {
        output.push_str("Exposure: unavailable\n");
        return;
    }
    for (name, label) in [("ui", "Web UI"), ("mcp", "MCP")] {
        if let Some(mode) = text(&value[name]["mode"]) {
            let mode = escape_terminal_text(mode);
            let _ = writeln!(output, "{label} exposure: {mode}");
        }
    }
}
