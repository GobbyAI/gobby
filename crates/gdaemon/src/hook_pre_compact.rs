//! Dormant PreCompact attention producer.

use std::future::Future;

use gobby_agents::attention::AttentionStore;
use gobby_core::domain_error::DomainErrorClass;
use gobby_ingress::{seams::HandlerError, sessions::lookup::BoundSession};
use gobby_workflows::event::HookEventType;
use serde_json::json;

/// Report compaction using the existing native attention owner when it is available.
pub async fn publish_pre_compact_attention(
    event_type: HookEventType,
    binding: Option<&BoundSession>,
    hub_machine: &str,
    store: Option<&AttentionStore>,
) -> Result<(), HandlerError> {
    let Some(store) = store else {
        return Ok(());
    };
    write_pre_compact_attention(
        event_type,
        binding,
        hub_machine,
        |key, text, ttl_ms| async move {
            match store.set_metadata(&key, &json!(text), &json!(ttl_ms)).await {
                Ok(_) => Ok(()),
                Err(error) if error.class() == DomainErrorClass::Validation => {
                    tracing::warn!("dropped invalid PreCompact attention metadata");
                    Ok(())
                }
                Err(_) => Err(HandlerError::Handler {
                    message: "attention_metadata_store.set: attention store unavailable".into(),
                }),
            }
        },
    )
    .await
}

/// Produce the attention update from an admitted hub-local row.
async fn write_pre_compact_attention<F>(
    event_type: HookEventType,
    binding: Option<&BoundSession>,
    hub_machine: &str,
    write: impl FnOnce(String, &'static str, u64) -> F,
) -> Result<(), HandlerError>
where
    F: Future<Output = Result<(), HandlerError>>,
{
    let Some(row) = binding.map(BoundSession::row).filter(|row| {
        event_type == HookEventType::PreCompact
            && !hub_machine.is_empty()
            && row.machine_id.as_deref() == Some(hub_machine)
            && !row.id.is_empty()
    }) else {
        return Ok(());
    };
    write(format!("session:{}", row.id), "compacting", 60_000).await
}

#[cfg(test)]
mod tests;
