//! gobby-worktrees and gobby-clones in the production gateway registry: both servers are
//! mounted with their recorded definitions, and a mounted tool runs with the daemon's pool,
//! home and effects.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use gobby_agents::checkout_tools::families;
use gobby_agents::effects::{CreateEffects, MachineEffects};
use gobby_core::family::{Extensions, FamilyContext};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_daemon::agent_effects::AgentEffects;
use gobby_daemon::checkout_create_effects::CheckoutCreateEffects;
use gobby_daemon::lifecycle::worker_ops::WorkerOps;
use gobby_daemon::mcp::registry_hook::{ServeDeps, TemplatesHome, production_registry};
use serde_json::{Value, json};
use uuid::Uuid;

use super::native::{expected_marker, marker, open};
use super::world::{CALLER_TIP, CLONE, Fixture, OWNER, PROJECT, STRANGER, WORKTREE};

const SERVERS: [(&str, usize); 2] = [("gobby-worktrees", 18), ("gobby-clones", 13)];

/// The production registry over the fixture's hub and home, as serve composes it.
fn mounted(fixture: &Fixture, services: &mut Extensions) -> Result<ToolRegistry> {
    services.insert(TemplatesHome(fixture.home.clone()));
    let effects: Arc<dyn MachineEffects> = Arc::new(AgentEffects::new(
        fixture.home.clone(),
        None,
        Arc::clone(&fixture.pool),
    ));
    services.insert(effects);
    Ok(production_registry(&mut ServeDeps {
        composer_release: None,
        pool: Arc::clone(&fixture.pool),
        services,
        worker_ops: WorkerOps::new(tokio::sync::watch::channel(None).1),
    })?)
}

fn caller(user: Uuid, project: Option<Uuid>) -> ToolContext {
    ToolContext {
        project_id: project.map(|project| project.to_string()),
        caller: Some(ToolCaller::ApiKey {
            user_id: user.to_string(),
        }),
        ..ToolContext::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_production_registry_serves_both_checkout_servers() -> Result<()> {
    let fixture = open().await?;
    let registry = mounted(&fixture, &mut Extensions::new())?;
    let recorded = ToolRegistry::new(families(FamilyContext::unconfigured()))?;
    for (server, count) in SERVERS {
        let definitions = |registry: &ToolRegistry| -> Vec<(String, String, Value, bool)> {
            registry
                .tools(server)
                .map(|tool| {
                    (
                        tool.name().to_owned(),
                        tool.description().to_owned(),
                        tool.input_schema().clone(),
                        tool.read_only(),
                    )
                })
                .collect()
        };
        let served = definitions(&registry);
        assert_eq!(served.len(), count, "{server}");
        assert_eq!(served, definitions(&recorded), "{server}");
    }
    Ok(())
}

/// A create through the mounted tool writes the isolation marker, which only the production
/// effects do, and the composer leaves those effects in the bag for the routes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mounted_create_runs_with_the_production_effects() -> Result<()> {
    let fixture = open().await?;
    let mut services = Extensions::new();
    let registry = mounted(&fixture, &mut services)?;
    let answer = registry
        .call(
            "gobby-worktrees",
            "create_worktree",
            caller(OWNER, Some(PROJECT)),
            json!({"branch_name": "seat"}),
        )
        .await?;
    let checkout = PathBuf::from(
        answer["worktree_path"]
            .as_str()
            .with_context(|| format!("expected a create, got {answer}"))?,
    );
    assert_eq!(marker(&checkout)?, expected_marker(&fixture, CALLER_TIP));
    assert!(
        services.get::<Arc<dyn CreateEffects>>().is_some(),
        "the routes share the effects"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn effects_already_in_the_bag_are_kept() -> Result<()> {
    let fixture = open().await?;
    let mut services = Extensions::new();
    let installed: Arc<dyn CreateEffects> = Arc::new(CheckoutCreateEffects::new(
        fixture.home.clone(),
        Arc::clone(&fixture.pool),
    ));
    services.insert(Arc::clone(&installed));
    let registry = mounted(&fixture, &mut services)?;
    assert!(
        registry
            .tool("gobby-worktrees", "create_worktree")
            .is_some()
    );
    let kept = services
        .get::<Arc<dyn CreateEffects>>()
        .context("create effects")?;
    assert!(Arc::ptr_eq(kept.as_ref(), &installed));
    Ok(())
}

/// Another user's delete is refused with every row, checkout and branch as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mounted_delete_refuses_another_users_checkout() -> Result<()> {
    let fixture = open().await?;
    let registry = mounted(&fixture, &mut Extensions::new())?;
    let before = fixture.snapshot().await?;
    for project in [Some(PROJECT), None] {
        for (server, tool, arguments) in [
            (
                "gobby-worktrees",
                "delete_worktree",
                json!({"worktree_id": WORKTREE, "force": true}),
            ),
            (
                "gobby-clones",
                "delete_clone",
                json!({"clone_id": CLONE, "force": true}),
            ),
        ] {
            let answer = registry
                .call(server, tool, caller(STRANGER, project), arguments)
                .await?;
            assert_eq!(
                answer,
                json!({
                    "success": false,
                    "error": "machine_not_owned",
                    "error_code": "machine_not_owned",
                    "stage": "none",
                }),
                "{tool} with project {project:?}"
            );
        }
    }
    assert_eq!(fixture.snapshot().await?, before);
    Ok(())
}
