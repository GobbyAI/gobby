//! Canonical attachment content URLs in a history response, at the namespace cut only.
//!
//! A `content_blocks` entry is projected only when it is an object of type `attachment`
//! whose `attachment` object has a canonical lowercase UUID `id` and a `content_url` that is
//! exactly `/api/chat/attachments/<that id>/content`, and a published, bound row binds that
//! attachment to this conversation or to the message that holds the entry. Nothing else in
//! the response changes, and stored JSON is never updated.

use std::collections::HashMap;

use gobby_core::postgres_pool::Pool;
use gobby_projects::attachments::namespace::AttachmentNamespace;
use serde_json::Value;
use uuid::Uuid;

use crate::store::StoreError;
use crate::wire::HistoryPage;

/// The binding of one published attachment row.
struct Binding {
    conversation_id: Option<String>,
    message_id: Option<String>,
}

pub(crate) async fn project(
    pool: &Pool,
    conversation: &str,
    namespace: AttachmentNamespace,
    page: &mut HistoryPage,
) -> Result<(), StoreError> {
    if namespace == AttachmentNamespace::Legacy {
        return Ok(());
    }
    let candidates: Vec<Uuid> = page
        .messages
        .iter()
        .filter_map(|message| message.optional.content_blocks.as_ref())
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(eligible)
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT id, conversation_id, message_id FROM chat_attachments
             WHERE id = ANY($1) AND published AND bound_at IS NOT NULL",
            &[&candidates],
        )
        .await?;
    let mut bindings = HashMap::with_capacity(rows.len());
    for row in rows {
        bindings.insert(
            row.try_get::<_, Uuid>(0)?,
            Binding {
                conversation_id: row.try_get(1)?,
                message_id: row.try_get(2)?,
            },
        );
    }
    for message in &mut page.messages {
        let message_id = message.id.to_string();
        let Some(Value::Array(blocks)) = message.optional.content_blocks.as_mut() else {
            continue;
        };
        for block in blocks {
            let Some(id) = eligible(block) else {
                continue;
            };
            let bound = bindings.get(&id).is_some_and(|binding| {
                binding.conversation_id.as_deref() == Some(conversation)
                    || binding.message_id.as_deref() == Some(message_id.as_str())
            });
            if let (true, Some(path)) = (bound, namespace.canonical_content_path(id)) {
                block["attachment"]["content_url"] = Value::String(path);
            }
        }
    }
    Ok(())
}

/// The attachment ID of a well-shaped entry whose URL is its legacy content URL.
fn eligible(block: &Value) -> Option<Uuid> {
    if block.get("type")?.as_str()? != "attachment" {
        return None;
    }
    let attachment = block.get("attachment")?.as_object()?;
    let text = attachment.get("id")?.as_str()?;
    let id = Uuid::try_parse(text).ok()?;
    // Uuid parsing also takes uppercase, simple and braced forms; only the stored form counts.
    if id.to_string() != text {
        return None;
    }
    let url = attachment.get("content_url")?.as_str()?;
    (url == format!("/api/chat/attachments/{text}/content")).then_some(id)
}
