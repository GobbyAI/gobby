//! The chat's own earlier messages, and whether they can reach Claude at all.
use gobby_chat::hosts::claude::ports::ClaudePort;
use gobby_chat::hosts::launch::LaunchHistory;
use serde_json::json;

use super::*;

/// One answer holds at most this many characters.
const ANSWER: usize = 9_950;

#[tokio::test]
async fn a_chat_is_given_its_own_stored_messages_only() -> Result<()> {
    let hub = Hub::open().await?;
    let mut target = hub.target.clone();
    // A web chat's conversation is its session.
    target.conversation_id = target.session_id.clone();
    let client = hub.pool().get().await?;
    client
        .batch_execute(&format!(
            "UPDATE sessions SET session_type = 'web_chat' WHERE id = '{}'",
            target.session_id
        ))
        .await?;
    let empty = hub.port.history(&target, None).await;
    assert!(matches!(empty, LaunchHistory::None));

    client
        .batch_execute(&format!(
            "INSERT INTO chat_messages (id, conversation_id, role, content, seq) VALUES \
             (gen_random_uuid(), '{chat}', 'user', 'question', 1), \
             (gen_random_uuid(), '{chat}', 'assistant', 'reply', 2)",
            chat = target.conversation_id
        ))
        .await?;
    let LaunchHistory::Loaded(messages) = hub.port.history(&target, None).await else {
        anyhow::bail!("the chat's own history should load");
    };
    let texts: Vec<_> = messages
        .iter()
        .map(|message| (message.role.as_str(), message.content.as_str()))
        .collect();
    assert_eq!(texts, [("user", "question"), ("assistant", "reply")]);

    // The source is passed on, and reading another session's messages is refused.
    let source = Some(hub.other.session_id.as_str());
    let other = hub.port.history(&target, source).await;
    assert!(matches!(other, LaunchHistory::Unreadable));
    let mut foreign = target.clone();
    foreign.project_id = hub.other.project_id.clone();
    let foreign = hub.port.history(&foreign, None).await;
    assert!(matches!(foreign, LaunchHistory::Unreadable));

    hub.store(&target, json!({"_web_chat_cleared": true}))
        .await?;
    let cleared = hub.port.history(&target, None).await;
    assert!(matches!(cleared, LaunchHistory::None));

    hub.store(&target, json!({})).await?;
    client
        .batch_execute("ALTER TABLE chat_messages RENAME TO fixture_unreadable")
        .await?;
    let unreadable = hub.port.history(&target, None).await;
    assert!(matches!(unreadable, LaunchHistory::Unreadable));
    Ok(())
}

#[tokio::test]
async fn only_text_without_a_break_cannot_be_delivered() -> Result<()> {
    let root = tempfile::tempdir()?;
    let port = port(root.path(), no_database()?, Uuid::new_v4());
    let words = "word ".repeat(ANSWER);
    assert!(port.deliverable("short"));
    assert!(port.deliverable(&words));
    let run = format!("before\n\n{}\n\nafter", "x".repeat(ANSWER + 50));
    assert!(!port.deliverable(&run));
    Ok(())
}
