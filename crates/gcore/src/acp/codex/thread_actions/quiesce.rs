//! Thread-scoped provider operations used by the checked quiesce path.

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{CodexClient, CodexThreadActionError, nonempty_id};

const MAX_DESCENDANT_PAGE_SIZE: u32 = 100;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DescendantPage {
    data: Vec<StoredThread>,
    // Only an explicit null proves that the listing is complete.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct StoredThread {
    #[serde(deserialize_with = "nonempty_id")]
    id: String,
    ephemeral: bool,
}

#[derive(Deserialize)]
struct ThreadReadReply {
    thread: ThreadWithParent,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadWithParent {
    #[serde(flatten)]
    identity: StoredThread,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    parent_thread_id: Option<String>,
}

impl CodexClient {
    /// Lists one page of stored spawned descendants of an exact root thread.
    pub async fn list_spawned_descendants(
        &self,
        root_thread_id: &str,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<(Vec<String>, Option<String>), CodexThreadActionError> {
        self.require_quiesce_attachment(root_thread_id)?;
        if !(1..=MAX_DESCENDANT_PAGE_SIZE).contains(&limit) || cursor == Some("") {
            return Err(CodexThreadActionError::InvalidReply);
        }
        let mut params = json!({"ancestorThreadId": root_thread_id, "limit": limit});
        if let Some(cursor) = cursor {
            params["cursor"] = json!(cursor);
        }
        let page: DescendantPage = self.thread_action("thread/list", params).await?;
        if page.data.len() > limit as usize
            || page
                .next_cursor
                .as_deref()
                .is_some_and(|next| next.is_empty() || Some(next) == cursor)
        {
            return Err(CodexThreadActionError::InvalidReply);
        }
        let mut seen = HashSet::with_capacity(page.data.len());
        for thread in &page.data {
            if thread.ephemeral
                || thread.id == root_thread_id
                || thread.id.trim().is_empty()
                || !seen.insert(thread.id.as_str())
            {
                return Err(CodexThreadActionError::InvalidReply);
            }
        }
        let descendants = page.data.into_iter().map(|thread| thread.id).collect();
        Ok((descendants, page.next_cursor))
    }

    /// Reads the parent of an exact stored thread without resuming it.
    pub async fn read_spawn_parent(
        &self,
        thread_id: &str,
    ) -> Result<Option<String>, CodexThreadActionError> {
        self.require_quiesce_attachment(thread_id)?;
        let reply: ThreadReadReply = self
            .thread_action(
                "thread/read",
                json!({"threadId": thread_id, "includeTurns": false}),
            )
            .await?;
        let thread = reply.thread;
        if thread.identity.ephemeral
            || thread.identity.id != thread_id
            || thread
                .parent_thread_id
                .as_deref()
                .is_some_and(|parent| parent.trim().is_empty() || parent == thread_id)
        {
            return Err(CodexThreadActionError::InvalidReply);
        }
        Ok(thread.parent_thread_id)
    }

    /// Cleans background terminals of the exact named thread.
    pub async fn clean_background_terminals(
        &self,
        thread_id: &str,
    ) -> Result<(), CodexThreadActionError> {
        self.require_quiesce_attachment(thread_id)?;
        let reply: Map<String, Value> = self
            .thread_action(
                "thread/backgroundTerminals/clean",
                json!({"threadId": thread_id}),
            )
            .await?;
        if !reply.is_empty() {
            return Err(CodexThreadActionError::InvalidReply);
        }
        Ok(())
    }

    fn require_quiesce_attachment(&self, thread_id: &str) -> Result<(), CodexThreadActionError> {
        if !self.shared.is_passive() || thread_id.trim().is_empty() {
            return Err(CodexThreadActionError::InvalidReply);
        }
        Ok(())
    }
}
