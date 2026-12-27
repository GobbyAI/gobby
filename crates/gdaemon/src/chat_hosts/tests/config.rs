use std::sync::atomic::{AtomicUsize, Ordering};

use gobby_chat::hosts::ChatHosts;
use gobby_chat::ws_config::{
    ChatMode, ConfigEffect, ConfigError, ConfigHost, IdleUpdate, PersonaDelivery, WorktreeSelector,
};
use gobby_core::admission::{Caller, Confinement};
use serde_json::{Value, json};

use super::*;
use crate::chat_hosts::config::ConfigPorts;
use crate::wake_host::{ResolvedRoute, TerminalRoute};

#[derive(Default)]
struct UnpublishedRoute(AtomicUsize);

impl TerminalRoute for UnpublishedRoute {
    fn resolve(&self) -> Option<ResolvedRoute> {
        self.0.fetch_add(1, Ordering::Relaxed);
        None
    }
}

fn ports(pool: Arc<Pool>, route: Arc<dyn TerminalRoute>) -> ConfigPorts {
    let hosts = Arc::new(ChatHosts::new(Arc::new(super::stored::unpublished(
        Arc::clone(&pool),
    ))));
    ConfigPorts::new(pool, MACHINE, hosts, route, Arc::new(|_| {}))
}

fn project_caller(project: Uuid) -> Caller {
    Caller::BrowserConfined(Confinement {
        user_id: OWNER.to_string(),
        project_id: project.to_string(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    })
}

fn config_error(error: ConfigError) -> anyhow::Error {
    anyhow::anyhow!("{}: {}", error.code, error.message)
}

#[test]
fn config_attached_and_worktree_lookup_are_scoped_to_the_caller() -> Result<()> {
    database(async |pool| {
        let port = ports(Arc::clone(&pool), Arc::new(UnpublishedRoute::default()));
        let caller = project_caller(PROJECT);
        let chat = CHAT.to_string();
        let attached = port
            .attached(&caller, &chat)
            .await
            .map_err(config_error)?
            .context("caller owns the attached chat")?;
        assert_eq!(attached.project_id, PROJECT.to_string());
        assert_eq!(attached.provider.as_deref(), Some("claude"));
        assert_eq!(attached.mode, Some(ChatMode::Bypass));
        assert!(attached.terminal.is_none());
        for id in [OTHER_CHAT, REMOTE_CHAT, Uuid::nil()] {
            assert!(
                port.attached(&caller, &id.to_string())
                    .await
                    .map_err(config_error)?
                    .is_none()
            );
        }

        let folder = tempfile::tempdir()?;
        let path = folder.path().canonicalize()?.to_string_lossy().into_owned();
        let worktree = Uuid::from_u128(10);
        pool.get()
            .await?
            .execute(
                "INSERT INTO worktrees (id, machine_id, project_id, branch_name, base_branch,
                                     worktree_path, status)
             VALUES ($1, $2, $3, 'fixture/branch', 'main', $4, 'active')",
                &[&worktree, &MACHINE, &PROJECT, &path],
            )
            .await?;
        let id = worktree.to_string();
        let project = PROJECT.to_string();
        let by_id = port
            .worktree(&caller, Some(&project), WorktreeSelector::Id(&id))
            .await
            .map_err(config_error)?;
        let by_path = port
            .worktree(&caller, Some(&project), WorktreeSelector::Path(&path))
            .await
            .map_err(config_error)?;
        assert_eq!(by_id.path, path);
        assert_eq!(by_id.branch.as_deref(), Some("fixture/branch"));
        assert_eq!(by_path, by_id);
        assert!(
            port.worktree(
                &project_caller(OTHER_PROJECT),
                Some(&project),
                WorktreeSelector::Id(&id)
            )
            .await
            .is_err()
        );
        assert!(
            port.validate_agent(&caller, Some(&project), Some("claude"), "absent-fixture")
                .await
                .is_err()
        );
        port.apply(
            &caller,
            ConfigEffect::PersistIdle {
                session_id: &chat,
                update: IdleUpdate::Worktree {
                    path: &by_id.path,
                    workspace_generation: 1,
                },
            },
        )
        .await
        .map_err(config_error)?;
        let stored = session_row(&pool, CHAT).await?;
        assert_eq!(stored.get::<_, &str>("status"), "idle");
        assert_eq!(stored.get::<_, &str>("workspace_path"), path);
        assert_eq!(stored.get::<_, i32>("workspace_generation"), 1);
        Ok(())
    })
}

#[test]
fn config_stopped_chat_accepts_live_mode_sync_and_commits_attached_mode_together() -> Result<()> {
    database(async |pool| {
        let port = ports(Arc::clone(&pool), Arc::new(UnpublishedRoute::default()));
        let chat = CHAT.to_string();
        let caller = project_caller(PROJECT);
        assert!(
            port.apply(
                &project_caller(OTHER_PROJECT),
                ConfigEffect::SyncLiveMode {
                    conversation_id: &chat,
                    mode: ChatMode::Plan,
                }
            )
            .await
            .is_err()
        );
        port.apply(
            &caller,
            ConfigEffect::SyncLiveMode {
                conversation_id: &chat,
                mode: ChatMode::Plan,
            },
        )
        .await
        .map_err(config_error)?;

        let persist = || ConfigEffect::PersistAttachedMode {
            session_id: &chat,
            mode: ChatMode::Plan,
        };
        assert!(
            port.apply(&project_caller(OTHER_PROJECT), persist())
                .await
                .is_err()
        );
        let before = session_row(&pool, CHAT).await?;
        assert_eq!(before.get::<_, &str>("chat_mode"), "bypass");
        assert_eq!(before.get::<_, Value>("variables"), json!({}));

        for _ in 0..2 {
            port.apply(&caller, persist()).await.map_err(config_error)?;
        }
        let after = session_row(&pool, CHAT).await?;
        assert_eq!(after.get::<_, &str>("chat_mode"), "plan");
        let variables = after.get::<_, Value>("variables");
        assert_eq!(variables["chat_mode"], "plan");
        assert_eq!(variables["mode_level"], 0);
        port.apply(
            &caller,
            ConfigEffect::PersistModeVariables {
                session_id: &chat,
                mode: ChatMode::Normal,
            },
        )
        .await
        .map_err(config_error)?;
        let updated = session_row(&pool, CHAT).await?;
        assert_eq!(updated.get::<_, &str>("chat_mode"), "plan");
        let variables = updated.get::<_, Value>("variables");
        assert_eq!(variables["chat_mode"], "normal");
        assert_eq!(variables["mode_level"], 1);
        Ok(())
    })
}

#[test]
fn config_idle_project_move_rechecks_scope_and_preserves_same_project_approvals() -> Result<()> {
    database(async |pool| {
        let port = ports(Arc::clone(&pool), Arc::new(UnpublishedRoute::default()));
        let chat = CHAT.to_string();
        let project = PROJECT.to_string();
        let other = OTHER_PROJECT.to_string();
        let caller = project_caller(PROJECT);
        for effect in [
            ConfigEffect::CancelTurn {
                conversation_id: &chat,
            },
            ConfigEffect::StopConversation {
                conversation_id: &chat,
            },
        ] {
            assert!(
                port.apply(&project_caller(OTHER_PROJECT), effect)
                    .await
                    .is_err()
            );
        }
        let move_to = |project_id| ConfigEffect::PersistIdle {
            session_id: &chat,
            update: IdleUpdate::Project {
                project_id,
                workspace_generation: 1,
            },
        };
        assert!(port.apply(&caller, move_to(&other)).await.is_err());
        port.apply(&caller, move_to(&project))
            .await
            .map_err(config_error)?;
        let same = session_row(&pool, CHAT).await?;
        assert_eq!(same.get::<_, Uuid>("project_id"), PROJECT);
        assert_eq!(same.get::<_, Value>("approved_tools_json"), json!(["Read"]));

        port.apply(&Caller::BreakGlass, move_to(&other))
            .await
            .map_err(config_error)?;
        let moved = session_row(&pool, CHAT).await?;
        assert_eq!(moved.get::<_, Uuid>("project_id"), OTHER_PROJECT);
        assert_eq!(moved.get::<_, &str>("status"), "idle");
        assert!(
            moved
                .get::<_, Option<Value>>("approved_tools_json")
                .is_none()
        );
        assert!(moved.get::<_, Option<&str>>("workspace_path").is_none());
        port.apply(
            &project_caller(OTHER_PROJECT),
            ConfigEffect::PersistIdle {
                session_id: &chat,
                update: IdleUpdate::Provider("codex"),
            },
        )
        .await
        .map_err(config_error)?;
        let switched = session_row(&pool, CHAT).await?;
        assert_eq!(switched.get::<_, &str>("source"), "codex");
        assert_eq!(switched.get::<_, &str>("status"), "idle");
        assert!(
            port.attached(&caller, &chat)
                .await
                .map_err(config_error)?
                .is_none()
        );
        Ok(())
    })
}

#[test]
fn config_persona_checks_scope_before_resolving_the_terminal_write_route() -> Result<()> {
    database(async |pool| {
        let route = Arc::new(UnpublishedRoute::default());
        let port = ports(pool, route.clone());
        let session = TERMINAL.to_string();
        let terminal = Uuid::from_u128(11).to_string();
        let persona = "fixture-persona";

        assert_eq!(
            port.dispatch_persona(&project_caller(OTHER_PROJECT), &session, &terminal, persona)
                .await,
            PersonaDelivery::Failed
        );
        assert_eq!(route.0.load(Ordering::Relaxed), 0);
        assert_eq!(
            port.dispatch_persona(&Caller::BreakGlass, &session, &terminal, persona)
                .await,
            PersonaDelivery::Failed
        );
        assert_eq!(route.0.load(Ordering::Relaxed), 1);
        Ok(())
    })
}
