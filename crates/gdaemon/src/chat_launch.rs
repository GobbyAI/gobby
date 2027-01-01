//! Launch inputs shared by chat preparation and the Claude history retry.

use gobby_chat::hosts::launch::{LaunchHistory, SandboxPolicy, SandboxSnapshot};
use gobby_chat::store::history;
use gobby_chat::wire::OptionalFields;
use gobby_chat::ws_turn::TurnIdentity;
use gobby_core::config::exact_key_default;
use gobby_core::family::ConfigEpoch;
use gobby_core::json::{CANONICAL, Json, dumps};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::chat_rows::read_for_prepare;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::node_commands::Sandbox;

const HISTORY_PAGE_SIZE: i64 = 512;
const SANDBOX_UNAVAILABLE: &str = "Chat sandbox policy is unavailable";

/// Build the guarded ACP host from the published configuration. Registration is separate.
#[cfg(unix)]
pub async fn configure_agy_acp(
    mut config: gobby_chat::hosts::AcpProviderConfig,
    guard: std::path::PathBuf,
    cwd: std::path::PathBuf,
    epoch: &ConfigEpoch,
) -> Result<gobby_chat::hosts::ConfiguredAcpHost, String> {
    const KEY: &str = "hooks.agy_acp_guard_timeout_ms";
    let deadline = match epoch.active_values.get(KEY) {
        Some(value) => value.as_u64(),
        None => exact_key_default(KEY).and_then(Value::as_u64),
    }
    .map(std::time::Duration::from_millis)
    .ok_or_else(|| "AGY guard deadline is unavailable".to_owned())?;
    let executable = config.executable.clone();
    tokio::task::spawn_blocking(move || {
        crate::nodes::agents::agy_gate::ensure_agy_binary(&executable, &cwd)
    })
    .await
    .map_err(|_| "AGY version check failed".to_owned())??;
    config.name = "agy".into();
    config.args = vec!["acp".into()];
    gobby_chat::hosts::ConfiguredAcpHost::new_agy(config, guard, deadline)
}

/// The published daemon-owned policy and its Python-compatible web-chat identity.
pub(crate) fn web_chat_sandbox(epoch: &ConfigEpoch) -> Result<SandboxSnapshot, &'static str> {
    if epoch.revision == 0 {
        return Err(SANDBOX_UNAVAILABLE);
    }
    let mut policy = json!({});
    for field in [
        "enabled",
        "backend",
        "mode",
        "allow_network",
        "extra_read_paths",
        "extra_write_paths",
        "extra_deny_read_paths",
        "extra_deny_write_paths",
        "allowed_domains",
        "denied_domains",
        "allow_git_network",
        "allow_package_registries",
        "allow_unix_sockets",
    ] {
        let key = format!("web_chat_sandbox.{field}");
        policy[field] = epoch
            .active_values
            .get(&key)
            .or_else(|| exact_key_default(&key))
            .cloned()
            .ok_or(SANDBOX_UNAVAILABLE)?;
    }
    serde_json::from_value::<Sandbox>(policy.clone()).map_err(|_| SANDBOX_UNAVAILABLE)?;
    let mut payload = policy.clone();
    payload["version"] = json!(2);
    payload["scope"] = json!("web_chat");
    let encoded = dumps(&Json::from(&payload), CANONICAL).map_err(|_| SANDBOX_UNAVAILABLE)?;
    let hash = format!("{:x}", Sha256::digest(encoded));
    resolve_sandbox_snapshot(&hash, Ok(Some(&policy)))
}

/// Read the prepared chat's own history for provider launch or retry.
pub async fn load_launch_history(
    pool: &Pool,
    machine: Uuid,
    target: &TurnIdentity,
    source_session_id: Option<&str>,
) -> LaunchHistory {
    if source_session_id.is_some() {
        tracing::warn!(target: "gobby.chat", "source-session history refused at launch");
        return LaunchHistory::Unreadable;
    }
    let (Ok(session), Ok(project)) = (
        Uuid::parse_str(&target.session_id),
        Uuid::parse_str(&target.project_id),
    ) else {
        return LaunchHistory::Unreadable;
    };
    if Uuid::parse_str(&target.conversation_id).ok() != Some(session) {
        return LaunchHistory::Unreadable;
    }
    let Ok(Some((row, cleared))) = pool
        .transaction(None, async |tx| {
            read_for_prepare(tx, session, project).await
        })
        .await
    else {
        return LaunchHistory::Unreadable;
    };
    if row.machine_id != machine || matches!(row.status.as_deref(), None | Some("deleted")) {
        return LaunchHistory::Unreadable;
    }
    if cleared {
        return LaunchHistory::None;
    }

    let conversation = session.to_string();
    let mut messages = Vec::new();
    let mut after_seq = 0;
    let mut through_seq = None;
    loop {
        let Ok(page) = history(pool, &conversation, after_seq, HISTORY_PAGE_SIZE).await else {
            return LaunchHistory::Unreadable;
        };
        let through = *through_seq.get_or_insert(page.max_seq);
        let Some(last) = page.messages.last() else {
            break;
        };
        after_seq = last.seq;
        messages.extend(
            page.messages
                .into_iter()
                .take_while(|message| message.seq <= through)
                .map(|mut message| {
                    message.optional = OptionalFields {
                        tool_calls: None,
                        content_blocks: None,
                        metadata: None,
                    };
                    message
                }),
        );
        if after_seq >= through {
            break;
        }
    }
    if messages.is_empty() {
        LaunchHistory::None
    } else {
        LaunchHistory::Loaded(messages)
    }
}

/// Accept only a readable snapshot with an explicit sandbox setting.
pub fn resolve_sandbox_snapshot(
    policy_hash: &str,
    stored: Result<Option<&Value>, &str>,
) -> Result<SandboxSnapshot, &'static str> {
    let policy = stored
        .map_err(|_| SANDBOX_UNAVAILABLE)?
        .ok_or(SANDBOX_UNAVAILABLE)?;
    let policy = match policy.get("enabled").and_then(Value::as_bool) {
        Some(false) => SandboxPolicy::Disabled,
        Some(true) => SandboxPolicy::Enabled(policy.clone()),
        None => return Err(SANDBOX_UNAVAILABLE),
    };
    Ok(SandboxSnapshot {
        policy_hash: policy_hash.to_owned(),
        policy,
    })
}
