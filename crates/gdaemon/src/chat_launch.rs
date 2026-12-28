//! Launch inputs shared by chat preparation and the Claude history retry.

use gobby_chat::hosts::launch::{LaunchHistory, SandboxPolicy, SandboxSnapshot};
use gobby_chat::store::history;
use gobby_chat::wire::OptionalFields;
use gobby_chat::ws_turn::TurnIdentity;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::chat_rows::read_for_prepare;
use serde_json::Value;
use uuid::Uuid;

const HISTORY_PAGE_SIZE: i64 = 512;
const SANDBOX_UNAVAILABLE: &str = "Chat sandbox policy is unavailable";

/// Read the prepared chat's own history for provider launch or retry.
pub async fn load_launch_history(
    pool: &Pool,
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
    if matches!(row.status.as_deref(), None | Some("deleted")) {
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
