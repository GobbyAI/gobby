//! Synthetic usage records and the stored rows that the usage tests compare.

use anyhow::Result;
use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};

use crate::support::SESSION;

/// Everything usage processing may change. `last_activity` is reduced to whether it moved.
pub const STATE: &str = "SELECT jsonb_build_object(
    'session', (SELECT jsonb_build_object(
        'model', model, 'context_window', context_window,
        'usage', jsonb_build_array(usage_input_tokens, usage_output_tokens,
            usage_cache_creation_tokens, usage_cache_read_tokens),
        'context', jsonb_build_array(context_used_tokens, context_usage_ratio,
            context_usage_source, context_usage_confidence, context_usage_updated_at IS NULL),
        'last_call', jsonb_build_array(last_prompt_input_tokens,
            last_prompt_uncached_input_tokens, last_prompt_cache_read_tokens,
            last_prompt_cache_creation_tokens, last_completion_output_tokens),
        'counts', jsonb_build_array(message_count, turn_count, tool_call_count),
        'last_assistant_content', last_assistant_content,
        'active', last_activity > '2020-01-01Z') FROM sessions WHERE id = $1),
    'events', (SELECT COALESCE(jsonb_agg(to_jsonb(e) - 'id' - 'created_at' ORDER BY e.id), '[]')
        FROM token_events e WHERE session_id = $1),
    'runs', (SELECT COALESCE(jsonb_agg(to_jsonb(r) - 'cost_amount'
            || jsonb_build_object('cost', trim_scale(cost_amount)::text) ORDER BY run_key), '[]')
        FROM session_reported_usage r WHERE session_id = $1))";

pub async fn state(pool: &Pool) -> Result<Value> {
    Ok(pool
        .get()
        .await?
        .query_one(STATE, &[&SESSION])
        .await?
        .get(0))
}

pub fn lines(records: &[Value]) -> String {
    records.iter().map(|record| format!("{record}\n")).collect()
}

pub fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub fn claude_call(id: &str, at: DateTime<Utc>, model: &str, text: &str, usage: Value) -> Value {
    json!({"type": "assistant", "uuid": format!("line-{id}"), "timestamp": stamp(at),
        "message": {"id": id, "role": "assistant", "model": model,
            "content": [{"type": "text", "text": text}], "usage": usage}})
}
