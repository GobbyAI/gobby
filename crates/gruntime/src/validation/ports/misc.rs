//! The remaining config validators: single-field ranges, section-level relations and
//! `DaemonConfig`'s own model validators. Feature candidates are in `features`.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

use super::{Port, as_f64, error, field, integer, map_text, number, str_field, text};
use crate::json::{Json, dumps};
use crate::pystr::{isspace, lower, repr, strip};
use crate::validation::schema::member;

pub(super) fn lookup(name: &str) -> Option<Port> {
    let name = name.strip_prefix("gobby.").unwrap_or(name);
    sections(name)
        .or_else(|| ranges(name))
        .or_else(|| memory_ranges(name))
}

/// Validators with logic beyond one numeric range.
fn sections(name: &str) -> Option<Port> {
    let port: Port = match name {
        "config.app.DaemonConfig.reject_removed_config_sections" => reject_removed_config_sections,
        "config.app.DaemonConfig.validate_mcp_allowed_hosts" => validate_mcp_allowed_hosts,
        "config.app.DaemonConfig._ui_and_funnel_ports_differ" => ui_and_funnel_ports_differ,
        "config.app.DaemonConfig.validate_hook_timeout_order" => validate_hook_timeout_order,
        "config.app.McpExposureConfig._funnel_port_is_allowed" => funnel_port_is_allowed,
        "config.cron.CronConfig.validate_check_interval" => clamp_check_interval,
        "config.database_concurrency.DatabaseConcurrencyConfig.validate_concurrency_value" => {
            validate_concurrency_value
        }
        "config.features.ToolResultOffloadConfig.validate_size_relationships" => {
            validate_size_relationships
        }
        "config.features.ChatConfig.validate_default_mode" => validate_default_mode,
        "config.features.ChatConfig.cap_attachment_total_by_file_product" => {
            cap_attachment_total_by_file_product
        }
        "config.persistence.FalkorConfig.validate_password" => validate_password,
        "config.persistence.MemoryConfig.reject_removed_keys" => reject_removed_memory_keys,
        "config.persistence.MemoryConfig.validate_backend" => validate_memory_backend,
        "config.sessions.ContextHandoffConfig.validate_threshold_order" => validate_threshold_order,
        "config.sessions.WakeReplayDelayConfig.validate_delay_order" => validate_wake_delay_order,
        // The `Literal` check refuses first, so the validator only sees allowed values.
        "config.skills.SkillsConfig.validate_injection_format" => |value| Ok(value.clone()),
        "config.tasks.WorkflowConfig.validate_timeout" => validate_workflow_timeout,
        "config.ui.UIConfig.validate_mode" => validate_ui_mode,
        "config.voice.VoiceConfig.validate_openai_compatible_audio_provider_ids" => {
            validate_audio_provider_ids
        }
        "pydantic._internal._generate_schema.GenerateSchema._path_schema.<locals>.path_validator" => {
            path_validator
        }
        _ => return None,
    };
    Some(port)
}

/// Single-field numeric ranges outside `gobby.config.persistence`.
fn ranges(name: &str) -> Option<Port> {
    let port: Port = match name {
        "config.app.DaemonConfig.validate_port"
        | "config.servers.WebSocketSettings.validate_port"
        | "config.ui.UIConfig.validate_port" => |value| {
            require(
                value,
                |port| (1024.0..=65535.0).contains(&port),
                "Port must be between 1024 and 65535",
            )
        },
        "config.app.DaemonConfig.validate_health_check_interval" => |value| {
            require(
                value,
                |seconds| (1.0..=300.0).contains(&seconds),
                "daemon_health_check_interval must be between 1.0 and 300.0 seconds",
            )
        },
        "config.bin_freshness.BinFreshnessConfig.validate_non_negative_seconds" => {
            |value| require(value, |v| v >= 0.0, "duration must be non-negative")
        }
        "config.bin_freshness.BinFreshnessConfig.validate_positive_seconds" => {
            |value| require(value, |v| v > 0.0, "duration must be positive")
        }
        "config.cron.CronConfig.validate_max_concurrent" => |value| {
            require(
                value,
                |v| v >= 1.0,
                "max_concurrent_jobs must be at least 1",
            )
        },
        "config.cron.CronConfig.validate_running_timeout" => |value| {
            require(
                value,
                |v| v >= 60.0,
                "running_timeout_seconds must be at least 60",
            )
        },
        "config.cron.CronConfig.validate_stale_run_grace" => |value| {
            require(
                value,
                |v| v >= 0.0,
                "stale_run_grace_seconds must be non-negative",
            )
        },
        "config.features.MetricsConfig.validate_list_limit" => {
            |value| require(value, |v| v >= 0.0, "list_limit must be non-negative")
        }
        "config.logging.LoggingSettings.validate_positive"
        | "config.logging.LoggingSettings.validate_positive_float"
        | "config.servers.WebSocketSettings.validate_positive"
        | "config.sessions.MessageTrackingConfig.validate_positive"
        | "config.sessions.SessionLifecycleConfig.validate_positive" => {
            |value| require(value, |v| v > 0.0, "Value must be positive")
        }
        "config.servers.MCPClientProxyConfig.validate_connect_timeout"
        | "config.servers.MCPClientProxyConfig.validate_timeout" => {
            |value| require(value, |v| v > 0.0, "Timeout must be positive")
        }
        "config.servers.MCPClientProxyConfig.validate_min_similarity" => {
            |value| require(value, unit, "min_similarity must be between 0.0 and 1.0")
        }
        "config.servers.MCPClientProxyConfig.validate_top_k" => {
            |value| require(value, |v| v > 0.0, "top_k must be positive")
        }
        "config.system_loops.AutomationLoopConfig.validate_interval" => {
            |value| require(value, |v| v >= 1.0, "interval_seconds must be at least 1")
        }
        "telemetry.config.TelemetrySettings.validate_sample_rate" => {
            |value| require(value, unit, "trace_sample_rate must be between 0.0 and 1.0")
        }
        _ => return None,
    };
    Some(port)
}

/// Single-field numeric ranges in `gobby.config.persistence`.
fn memory_ranges(name: &str) -> Option<Port> {
    let port: Port = match name.strip_prefix("config.persistence.")? {
        "FalkorConfig.validate_score" | "MemoryConfig.validate_probability" => {
            |value| require(value, unit, "Value must be between 0.0 and 1.0")
        }
        "EmbeddingsConfig.validate_dim" => {
            |value| require(value, |v| v >= 1.0, "dim must be at least 1")
        }
        "MemoryDreamConfig.validate_positive_int" => {
            |value| require(value, |v| v >= 1.0, "value must be at least 1")
        }
        "MemoryDreamConfig.validate_positive_float" => {
            |value| require(value, |v| v > 0.0, "value must be greater than 0")
        }
        "MemoryDreamConfig.validate_confidence" => {
            |value| require(value, unit, "confidence must be between 0.0 and 1.0")
        }
        "MemoryConfig.validate_positive_links" => {
            |value| require(value, |v| v >= 1.0, "crossref_max_links must be at least 1")
        }
        "MemoryConfig.validate_half_life" => |value| {
            require(
                value,
                |v| v >= 0.0,
                "temporal_decay_half_life_days must be >= 0",
            )
        },
        "MemoryConfig.validate_edge_half_life" => {
            |value| require(value, |v| v >= 0.0, "edge_half_life_days must be >= 0")
        }
        "MemoryConfig.validate_cluster_expansion" => |value| {
            require(
                value,
                |v| v >= 0.0,
                "cluster_expansion_per_entity must be >= 0",
            )
        },
        "MemoryConfig.validate_cluster_min_cluster_size" => {
            |value| require(value, |v| v >= 2.0, "cluster_min_cluster_size must be >= 2")
        }
        "MemoryConfig.validate_cluster_min_samples" => |value| {
            require(
                value,
                |v| v >= 1.0,
                "cluster_min_samples must be None or >= 1",
            )
        },
        _ => return None,
    };
    Some(port)
}

/// A validated number, refused with `message` unless `accepts` takes it; null passes.
fn require(value: &Json, accepts: fn(f64) -> bool, message: &str) -> Result<Json, String> {
    match as_f64(value) {
        Some(number) if !accepts(number) => error(message),
        _ => Ok(value.clone()),
    }
}

fn unit(value: f64) -> bool {
    (0.0..=1.0).contains(&value)
}

/// `DaemonConfig.reject_removed_config_sections` (before the model), in Python's order.
fn reject_removed_config_sections(value: &Json) -> Result<Json, String> {
    const RECALL: &str = "config has been removed. Automatic memory recall injection no longer \
                          exists; agents search gobby-memory directly.";
    const REMOVED: [(&str, &str); 6] = [
        (
            "conductor",
            "config has been removed. Remove the top-level conductor section.",
        ),
        ("memory_recall_helper", RECALL),
        ("memory_recall", RECALL),
        (
            "memory_usefulness",
            "config has been removed with the recall-signal stack. Remove the top-level \
             memory_usefulness section.",
        ),
        (
            "memory_sync",
            "config has been removed. Use memory_backup instead.",
        ),
        (
            "local",
            "config has been removed. Use ai.generation.endpoints.<name> instead.",
        ),
    ];
    match REMOVED
        .iter()
        .find(|(section, _)| member(value, section).is_some())
    {
        Some((section, message)) => error(format!("{section} {message}")),
        None => Ok(value.clone()),
    }
}

/// `_MCP_ALLOWED_HOST_PATTERN`, anchored as `fullmatch`.
static MCP_ALLOWED_HOST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A(?:\[[0-9a-f:.]+\]|[a-z0-9-]+(?:\.[a-z0-9-]+)*)(?::(?:[0-9]{1,5}|\*))?\z")
        .expect("a constant pattern")
});

/// `DaemonConfig.validate_mcp_allowed_hosts`: Host header values only.
fn validate_mcp_allowed_hosts(hosts: &Json) -> Result<Json, String> {
    if let Json::Array(entries) = hosts
        && let Some(host) = entries
            .iter()
            .filter_map(text)
            .find(|host| !MCP_ALLOWED_HOST.is_match(host))
    {
        return error(format!(
            "mcp_allowed_hosts entry {} must be a lowercase Host header value such as \
             'myhost.tail4125a0.ts.net' or 'myhost.tail4125a0.ts.net:8443' (no scheme or path); \
             append ':*' to accept any port",
            repr(host)
        ));
    }
    Ok(hosts.clone())
}

/// `McpExposureConfig._funnel_port_is_allowed`: `TAILSCALE_FUNNEL_PORTS`.
fn funnel_port_is_allowed(exposure: &Json) -> Result<Json, String> {
    let port = number(exposure, "port");
    if str_field(exposure, "mode") == "funnel" && ![443.0, 8443.0, 10000.0].contains(&port) {
        return error(format!(
            "mcp_exposure.port {} cannot be published with Funnel; use 443, 8443 or 10000",
            dumps(field(exposure, "port"))
        ));
    }
    Ok(exposure.clone())
}

/// `DaemonConfig._ui_and_funnel_ports_differ`: a Funnel port carries only `/mcp`.
fn ui_and_funnel_ports_differ(config: &Json) -> Result<Json, String> {
    let (mcp, ui) = (field(config, "mcp_exposure"), field(config, "ui_exposure"));
    if str_field(mcp, "mode") == "funnel"
        && str_field(ui, "mode") == "tailnet"
        && field(ui, "port") == field(mcp, "port")
    {
        return error(format!(
            "ui_exposure.port {} is the Funnel port for /mcp; the tailnet UI must use a \
             different port",
            dumps(field(ui, "port"))
        ));
    }
    Ok(config.clone())
}

/// `gobby.hooks.effect_deadline.BLOCKING_EFFECT_BUDGET_SECONDS`.
const BLOCKING_EFFECT_BUDGET_SECONDS: f64 = 20.0;
/// `gobby.config.hooks.HOOK_TRANSPORT_WINDOW_SECONDS`.
const HOOK_TRANSPORT_WINDOW_SECONDS: f64 = 30.0;

/// `DaemonConfig.validate_hook_timeout_order`: each hook layer outlives the one inside.
fn validate_hook_timeout_order(config: &Json) -> Result<Json, String> {
    let hooks = field(config, "hooks");
    let ladder = [
        BLOCKING_EFFECT_BUDGET_SECONDS,
        number(field(config, "workflow"), "timeout"),
        number(hooks, "adapter_timeout"),
        HOOK_TRANSPORT_WINDOW_SECONDS,
        number(hooks, "provider_timeout"),
    ];
    if !ladder.windows(2).all(|pair| pair[0] < pair[1]) {
        return error(format!(
            "Hook timeouts must satisfy blocking-effect budget \
             ({BLOCKING_EFFECT_BUDGET_SECONDS}s) < workflow.timeout < hooks.adapter_timeout \
             < ghook transport window ({HOOK_TRANSPORT_WINDOW_SECONDS}s) \
             < hooks.provider_timeout"
        ));
    }
    Ok(config.clone())
}

/// `CronConfig.validate_check_interval`: at least a minute, silently.
fn clamp_check_interval(value: &Json) -> Result<Json, String> {
    Ok(match as_f64(value) {
        Some(seconds) if seconds < 60.0 => Json::Int("60".to_string()),
        _ => value.clone(),
    })
}

/// `DatabaseConcurrencyConfig.validate_concurrency_value` (before the field).
fn validate_concurrency_value(value: &Json) -> Result<Json, String> {
    match value {
        Json::Str(auto) if auto == "auto" => Ok(value.clone()),
        Json::Int(_) => require(value, |v| v >= 1.0, "must be 'auto' or a positive integer"),
        _ => error("must be 'auto' or an integer"),
    }
}

/// `ToolResultOffloadConfig.validate_size_relationships`.
fn validate_size_relationships(config: &Json) -> Result<Json, String> {
    let threshold = number(config, "threshold_chars");
    let envelope = number(config, "max_envelope_chars");
    if envelope >= threshold {
        return error("max_envelope_chars must be less than threshold_chars");
    }
    if number(config, "preview_chars") > envelope {
        return error("preview_chars cannot exceed max_envelope_chars");
    }
    if number(config, "max_stored_chars") < threshold {
        return error("max_stored_chars cannot be less than threshold_chars");
    }
    Ok(config.clone())
}

/// `ChatConfig.validate_default_mode`.
fn validate_default_mode(value: &Json) -> Result<Json, String> {
    map_text(value, |mode| match mode {
        "accept_edits" | "bypass" | "normal" | "plan" => Ok(mode.to_string()),
        _ => error(format!(
            "default_mode must be one of ['accept_edits', 'bypass', 'normal', 'plan'], \
             got '{mode}'"
        )),
    })
}

/// `ChatConfig.cap_attachment_total_by_file_product`. The field bounds keep the product
/// far below 2^53, so `f64` is exact.
fn cap_attachment_total_by_file_product(config: &Json) -> Result<Json, String> {
    let product = number(config, "attachment_max_file_bytes")
        * number(config, "attachment_max_files_per_message");
    if number(config, "attachment_max_total_bytes_per_message") > product {
        return error(
            "attachment_max_total_bytes_per_message cannot exceed \
             attachment_max_file_bytes * attachment_max_files_per_message",
        );
    }
    Ok(config.clone())
}

/// `FalkorConfig.validate_password`: a password Docker's boundary round-trips.
fn validate_password(value: &Json) -> Result<Json, String> {
    map_text(value, |password| {
        if password.is_empty() {
            return error("FalkorDB password must not be empty");
        }
        if password.chars().any(isspace) {
            return error("FalkorDB password must not contain whitespace");
        }
        if password
            .chars()
            .any(|character| character.is_ascii_control())
        {
            return error("FalkorDB password must not contain ASCII control characters");
        }
        if !password.is_ascii() {
            return error(
                "FalkorDB password must use printable ASCII only (Docker round-trip constraint)",
            );
        }
        Ok(password.to_string())
    })
}

/// `REMOVED_MEMORY_CONFIG_KEYS`, sorted.
const REMOVED_MEMORY_KEYS: [&str; 10] = [
    "fitted_recall_decision_path",
    "recall_drift_accuracy_drop",
    "recall_drift_interval_hours",
    "recall_drift_monitor_enabled",
    "recall_signal_hub",
    "recall_signal_log_max_mb",
    "recall_signal_log_path",
    "recall_signal_logging",
    "shadow_relevance_judging",
    "use_fitted_recall_constants",
];

/// `MemoryConfig.reject_removed_keys` (before the model).
fn reject_removed_memory_keys(value: &Json) -> Result<Json, String> {
    let removed: Vec<&str> = REMOVED_MEMORY_KEYS
        .into_iter()
        .filter(|key| member(value, key).is_some())
        .collect();
    let Some(first) = removed.first() else {
        return Ok(value.clone());
    };
    let listed: Vec<String> = removed.iter().map(|key| format!("memory.{key}")).collect();
    error(format!(
        "memory.{first} config has been removed with the recall-signal stack. Remove: {}",
        listed.join(", ")
    ))
}

/// `MemoryConfig.validate_backend`.
fn validate_memory_backend(value: &Json) -> Result<Json, String> {
    map_text(value, |backend| match backend {
        "local" | "null" => Ok(backend.to_string()),
        _ => error(format!(
            "Invalid backend '{backend}'. Must be one of: ['local', 'null']"
        )),
    })
}

/// `ContextHandoffConfig.validate_threshold_order`. Token counts have no upper bound,
/// so they compare as integers.
fn validate_threshold_order(config: &Json) -> Result<Json, String> {
    let tokens = |name| integer(config, name);
    if tokens("block_tokens") < tokens("warn_tokens") {
        return error("block_tokens must be greater than or equal to warn_tokens");
    }
    if number(config, "small_window_block_ratio") <= number(config, "small_window_warn_ratio") {
        return error("small_window_block_ratio must be greater than small_window_warn_ratio");
    }
    if tokens("extended_window_tokens") <= tokens("small_window_tokens") {
        return error("extended_window_tokens must be greater than small_window_tokens");
    }
    if tokens("extended_block_tokens") < tokens("extended_warn_tokens") {
        return error(
            "extended_block_tokens must be greater than or equal to extended_warn_tokens",
        );
    }
    Ok(config.clone())
}

fn validate_wake_delay_order(config: &Json) -> Result<Json, String> {
    if integer(config, "min_seconds") > integer(config, "max_seconds") {
        return error("min_seconds must be less than or equal to max_seconds");
    }
    Ok(config.clone())
}

/// `gobby.config.tasks.DEFAULT_WORKFLOW_TIMEOUT_SECONDS`.
const DEFAULT_WORKFLOW_TIMEOUT_SECONDS: f64 = 24.0;

/// `WorkflowConfig.validate_timeout`: zero selects the default.
fn validate_workflow_timeout(value: &Json) -> Result<Json, String> {
    match as_f64(value) {
        Some(seconds) if !seconds.is_finite() || seconds < 0.0 => {
            error("Timeout must be finite and non-negative")
        }
        Some(0.0) => Ok(Json::Float(DEFAULT_WORKFLOW_TIMEOUT_SECONDS)),
        _ => Ok(value.clone()),
    }
}

/// `UIConfig.validate_mode`.
fn validate_ui_mode(value: &Json) -> Result<Json, String> {
    map_text(value, |mode| match mode {
        "auto" | "production" | "dev" => Ok(mode.to_string()),
        _ => error("UI mode must be 'auto', 'production', or 'dev'"),
    })
}

/// `VoiceConfig.validate_openai_compatible_audio_provider_ids`, with
/// `_normalize_audio_provider_id` and `_RESERVED_AUDIO_PROVIDER_IDS`.
fn validate_audio_provider_ids(bindings: &Json) -> Result<Json, String> {
    if let Json::Array(entries) = bindings {
        let mut seen = BTreeSet::new();
        for binding in entries {
            let provider = str_field(binding, "provider");
            let normalized = lower(strip(provider));
            if normalized.is_empty() {
                return error("openai_compatible_audio provider must not be empty");
            }
            if normalized == "whisper" {
                return error(format!(
                    "openai_compatible_audio provider id {} is reserved by built-in audio bindings",
                    repr(provider)
                ));
            }
            if !seen.insert(normalized) {
                return error(format!(
                    "openai_compatible_audio provider ids must be unique case-insensitively: {}",
                    repr(provider)
                ));
            }
        }
    }
    Ok(bindings.clone())
}

/// pydantic's `path_validator`, then the dump: `str(PosixPath(text))`.
fn path_validator(value: &Json) -> Result<Json, String> {
    map_text(value, |path| {
        // POSIX keeps exactly two leading slashes; any other run is one.
        let root = match path.len() - path.trim_start_matches('/').len() {
            0 => "",
            2 => "//",
            _ => "/",
        };
        let parts: Vec<&str> = path
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .collect();
        let normalized = format!("{root}{}", parts.join("/"));
        Ok(if normalized.is_empty() {
            ".".to_string()
        } else {
            normalized
        })
    })
}
