use gobby_chat::hosts::launch::{LaunchHistory, SandboxPolicy};
use gobby_chat::hosts::ports::HostPorts;
use gobby_chat::ws_config::ChatMode;
use gobby_chat::ws_turn::TurnRequest;
use gobby_core::bootstrap::{DEFAULT_DAEMON_PORT, DEFAULT_WEBSOCKET_PORT};
use gobby_core::family::ConfigEpoch;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::*;
use crate::chat_hosts::stored::StoredPorts;

fn ports(pool: Arc<Pool>, config: watch::Receiver<ConfigEpoch>) -> StoredPorts {
    StoredPorts::new(
        pool,
        MACHINE,
        config,
        Arc::new(|_| {}),
        None,
        (DEFAULT_DAEMON_PORT, DEFAULT_WEBSOCKET_PORT),
    )
}

pub(super) fn unpublished(pool: Arc<Pool>) -> StoredPorts {
    ports(pool, watch::channel(ConfigEpoch::unpublished()).1)
}

#[test]
fn launch_uses_owned_workspace_and_current_resume_state() -> Result<()> {
    database(async |pool| {
        let workspace = tempfile::tempdir()?;
        let root = workspace.path().to_str().context("fixture workspace")?;
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ($1, $2, $3)",
                &[&MACHINE, &PROJECT, &root],
            )
            .await?;
        client
            .execute(
                "UPDATE sessions SET sandbox_enabled = false, reasoning_effort = 'high'
                 WHERE id = $1",
                &[&CHAT],
            )
            .await?;
        drop(client);
        let epoch = ConfigEpoch {
            revision: 1,
            active_values: Arc::new(
                [("web_chat_sandbox.enabled".into(), json!(false))]
                    .into_iter()
                    .collect(),
            ),
        };
        let (_publish, config) = watch::channel(epoch);
        let port = ports(Arc::clone(&pool), config);
        let request = TurnRequest {
            target: target(CHAT),
            request_id: "fixture-turn".into(),
            message_id: None,
            provider: Some("claude".into()),
            model: None,
            content: "fixture prompt".into(),
            content_blocks: vec![],
            pending: None,
            live_config: None,
            injected_context: None,
        };
        let row = port
            .read(&request.target.conversation_id, None)
            .await
            .map_err(anyhow::Error::msg)?
            .context("the authorized chat row")?;
        assert!(
            unpublished(Arc::clone(&pool))
                .launch("claude", &request, &row)
                .await
                .is_err()
        );
        let launch = port
            .launch("claude", &request, &row)
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(launch.cwd, workspace.path());
        assert_eq!(launch.model.as_deref(), Some("fixture-model"));
        assert_eq!(launch.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(launch.permission_mode, ChatMode::Bypass);
        assert!(matches!(launch.sandbox.policy, SandboxPolicy::Disabled));
        assert_eq!(
            launch.provider_resume_id.as_deref(),
            Some("first-provider-id")
        );
        assert!(matches!(launch.history, LaunchHistory::None));
        let defaults = watch::channel(ConfigEpoch {
            revision: 2,
            active_values: Arc::default(),
        })
        .1;
        let default_launch = ports(Arc::clone(&pool), defaults)
            .launch("claude", &request, &row)
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(matches!(
            default_launch.sandbox.policy,
            SandboxPolicy::Enabled(_)
        ));

        assert!(
            port.clear(&request.target)
                .await
                .map_err(anyhow::Error::msg)?
        );
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO chat_messages (id, conversation_id, role, content, seq)
                 VALUES ($1, $2, 'user', 'late stored history', 1)",
                &[&Uuid::new_v4(), &request.target.conversation_id],
            )
            .await?;
        drop(client);
        let cleared = port
            .read(&request.target.conversation_id, None)
            .await
            .map_err(anyhow::Error::msg)?
            .context("the cleared chat row")?;
        let launch = port
            .launch("claude", &request, &cleared)
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(launch.provider_resume_id.is_none());
        assert!(matches!(launch.history, LaunchHistory::None));
        assert!(port.launch("agy", &request, &cleared).await.is_err());

        let client = pool.get().await?;
        client
            .execute(
                "UPDATE sessions SET machine_id = $1 WHERE id = $2",
                &[&OTHER_MACHINE, &CHAT],
            )
            .await?;
        drop(client);
        assert!(port.launch("claude", &request, &cleared).await.is_err());
        Ok(())
    })
}

#[test]
fn stored_chat_reads_only_the_canonical_local_web_chat() -> Result<()> {
    database(async |pool| {
        let port = unpublished(pool);
        let chat = target(CHAT);
        let row = port
            .read(&chat.conversation_id, Some(&chat.session_id))
            .await
            .map_err(anyhow::Error::msg)?
            .context("the canonical web chat is available")?;
        assert_eq!(row.target, chat);
        assert_eq!(row.config.provider.as_deref(), Some("claude"));
        assert_eq!(row.config.mode, ChatMode::Bypass);
        assert_eq!(row.model.as_deref(), Some("fixture-model"));
        assert_eq!(row.approved_tools, ["tool:Read"]);
        assert!(!row.ended);
        assert!(row.cleared_external_id.is_none());

        for (key, hint) in [
            (chat.conversation_id, Some(OTHER_CHAT.to_string())),
            (TERMINAL.to_string(), None),
            (REMOTE_CHAT.to_string(), None),
            ("not-a-session".into(), Some(chat.session_id)),
        ] {
            assert!(
                port.read(&key, hint.as_deref())
                    .await
                    .map_err(anyhow::Error::msg)?
                    .is_none()
            );
        }
        Ok(())
    })
}

#[test]
fn stored_chat_clear_marker_requires_the_pinned_provider_id_to_reactivate() -> Result<()> {
    database(async |pool| {
        let port = unpublished(Arc::clone(&pool));
        let chat = target(CHAT);
        assert!(port.clear(&chat).await.map_err(anyhow::Error::msg)?);
        let cleared = port
            .read(&chat.conversation_id, None)
            .await
            .map_err(anyhow::Error::msg)?
            .context("clear keeps the durable row")?;
        assert_eq!(
            cleared.cleared_external_id.as_deref(),
            Some("first-provider-id")
        );
        assert!(cleared.approved_tools.is_empty());

        let other = TurnIdentity {
            project_id: OTHER_PROJECT.to_string(),
            ..chat.clone()
        };
        assert!(
            !port
                .activate(&other, Some("first-provider-id"))
                .await
                .map_err(anyhow::Error::msg)?
        );
        for pin in [None, Some("obsolete-provider-id")] {
            assert!(
                !port
                    .activate(&chat, pin)
                    .await
                    .map_err(anyhow::Error::msg)?
            );
        }
        let still_cleared = session_row(&pool, CHAT).await?;
        assert_eq!(
            still_cleared.get::<_, &str>("external_id"),
            "first-provider-id"
        );
        assert_eq!(
            still_cleared.get::<_, Value>("variables")["_web_chat_cleared"],
            true
        );

        assert!(
            port.activate(&chat, Some("first-provider-id"))
                .await
                .map_err(anyhow::Error::msg)?
        );
        let active = session_row(&pool, CHAT).await?;
        assert_eq!(active.get::<_, &str>("status"), "active");
        assert!(
            active
                .get::<_, &str>("external_id")
                .starts_with("web-chat-bootstrap:")
        );
        assert!(
            active
                .get::<_, Value>("variables")
                .get("_web_chat_cleared")
                .is_none()
        );
        Ok(())
    })
}

#[test]
fn stored_chat_approval_rechecks_identity_and_stores_a_canonical_key_once() -> Result<()> {
    database(async |pool| {
        let port = unpublished(Arc::clone(&pool));
        let chat = target(CHAT);
        let stale = TurnIdentity {
            project_id: OTHER_PROJECT.to_string(),
            ..chat.clone()
        };
        let wrong_conversation = TurnIdentity {
            conversation_id: OTHER_CHAT.to_string(),
            ..chat.clone()
        };
        for target in [
            &stale,
            &wrong_conversation,
            &target(REMOTE_CHAT),
            &target(TERMINAL),
        ] {
            assert!(port.persist_approval(target, "tool:Edit").await.is_err());
        }
        let untouched = session_row(&pool, CHAT).await?;
        assert_eq!(
            untouched.get::<_, Value>("approved_tools_json"),
            json!(["Read"])
        );

        for _ in 0..2 {
            port.persist_approval(&chat, "tool:Edit")
                .await
                .map_err(anyhow::Error::msg)?;
        }
        let stored = session_row(&pool, CHAT)
            .await?
            .get::<_, Value>("approved_tools_json");
        let keys = stored.as_array().context("stored approval list")?;
        assert_eq!(keys.len(), 2);
        assert!(keys.contains(&json!("tool:Read")));
        assert!(keys.contains(&json!("tool:Edit")));

        pool.get()
            .await?
            .execute(
                "UPDATE sessions SET status = 'expired' WHERE id = $1",
                &[&CHAT],
            )
            .await?;
        assert!(port.persist_approval(&chat, "tool:Write").await.is_err());
        assert_eq!(
            session_row(&pool, CHAT)
                .await?
                .get::<_, Value>("approved_tools_json"),
            stored
        );
        assert!(port.clear(&chat).await.map_err(anyhow::Error::msg)?);
        assert!(port.persist_approval(&chat, "tool:Write").await.is_err());
        assert!(
            session_row(&pool, CHAT)
                .await?
                .get::<_, Option<Value>>("approved_tools_json")
                .is_none()
        );
        Ok(())
    })
}

#[test]
fn stored_chat_rules_distinguish_unpublished_and_published_empty() -> Result<()> {
    database(async |pool| {
        let (publish, config) = watch::channel(ConfigEpoch::unpublished());
        let port = ports(pool, config);
        assert_eq!(port.global_rules(), None);
        publish.send_replace(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(
                [("tool_approvals.global_rules".into(), json!([]))]
                    .into_iter()
                    .collect(),
            ),
        });
        assert_eq!(port.global_rules(), Some(json!([])));
        Ok(())
    })
}

#[test]
fn stored_chat_route_settlement_preserves_claude_and_refuses_stale_ownership() -> Result<()> {
    database(async |pool| {
        let port = unpublished(Arc::clone(&pool));
        let context = json!({
            "_local_context_route": {"model": "prepared-by-claude"},
            "_local_context_observation": {"effective_limit": 4096},
            "unrelated": true,
        });
        pool.get()
            .await?
            .execute(
                "INSERT INTO session_variables (session_id, variables, updated_at)
             VALUES ($1, $3, now()), ($2, $3, now())",
                &[&CHAT, &OTHER_CHAT, &context],
            )
            .await?;

        let claude = target(CHAT);
        port.set_context_route(&claude, "endpoint:fixture")
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(
            session_row(&pool, CHAT).await?.get::<_, Value>("variables"),
            context
        );

        let stale = target(OTHER_CHAT);
        assert!(port.set_context_route(&stale, "standard").await.is_err());
        assert_eq!(
            session_row(&pool, OTHER_CHAT)
                .await?
                .get::<_, Value>("variables"),
            context
        );
        let codex = TurnIdentity {
            project_id: OTHER_PROJECT.to_string(),
            ..stale
        };
        port.set_context_route(&codex, "standard")
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(
            session_row(&pool, OTHER_CHAT)
                .await?
                .get::<_, Value>("variables"),
            json!({"unrelated": true})
        );

        pool.revoke_fence();
        assert!(
            port.set_context_route(&claude, "endpoint:fixture")
                .await
                .is_err()
        );
        assert_eq!(
            session_row(&pool, CHAT).await?.get::<_, Value>("variables"),
            context
        );
        Ok(())
    })
}

#[test]
fn stored_chat_plan_timeout_persists_mode_only_for_the_current_identity() -> Result<()> {
    database(async |pool| {
        let port = unpublished(Arc::clone(&pool));
        let chat = target(CHAT);
        let stale = TurnIdentity {
            project_id: OTHER_PROJECT.to_string(),
            ..chat.clone()
        };
        assert!(port.plan_timed_out(&stale).await.is_err());
        let before = session_row(&pool, CHAT).await?;
        assert_eq!(before.get::<_, &str>("chat_mode"), "bypass");
        assert_eq!(before.get::<_, Value>("variables"), json!({}));

        port.plan_timed_out(&chat)
            .await
            .map_err(anyhow::Error::msg)?;
        let after = session_row(&pool, CHAT).await?;
        assert_eq!(after.get::<_, &str>("chat_mode"), "plan");
        let variables = after.get::<_, Value>("variables");
        assert_eq!(variables["chat_mode"], "plan");
        assert_eq!(variables["mode_level"], 0);
        Ok(())
    })
}
