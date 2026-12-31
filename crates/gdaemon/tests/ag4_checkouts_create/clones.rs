//! Exercise native clone creation through the checkout MCP family in disposable repositories.

use anyhow::{Context, Result};
use gobby_agents::checkout_tools::families;
use gobby_agents::mcp::{VerifiedCurrentSession, call_with_session};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::mcp::routing::{Backend, BackendTable};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

use super::world::{
    BASE, CALLER_TIP, Effect, Fixture, OWNER, PARENT, PROJECT, PROJECT_HOME, Setup,
};
use super::world::{Call, MarkerChange, api_key, git, recorded_git};

const SERVER: &str = "gobby-clones";
const TOOL: &str = "create_clone";
const CASES: &str = include_str!(
    "../../../../tests/fixtures/port/ag4-checkouts/cases/mcp-gobby-clones-create-clone.json"
);

#[path = "clone_defense.rs"]
mod defense;

async fn create(fixture: &Fixture, arguments: &Value) -> Value {
    let mut result = call_with_session(
        &fixture.context,
        PROJECT,
        &api_key(),
        VerifiedCurrentSession::from_verified_dispatch(PARENT),
        SERVER,
        TOOL,
        arguments,
    )
    .await
    .unwrap_or_else(|error| gobby_core::domain_error::mcp::error_result(&error));
    if result["success"] == true {
        result.as_object_mut().unwrap().remove("success");
    }
    json!({"result": result})
}

fn clone_path(fixture: &Fixture, name: &str) -> PathBuf {
    fixture.home.join("clones").join(PROJECT_HOME).join(name)
}

fn recorded_rows(case: &Value, phase: &str) -> Value {
    json!({
        "worktrees": case["db"][phase]["worktrees"],
        "clones": case["db"][phase]["clones"],
        "artifacts": [],
    })
}

#[test]
fn clone_create_stays_proxy_by_default() -> Result<()> {
    let registry = ToolRegistry::new(families(gobby_core::family::FamilyContext::unconfigured()))?;
    let routes = BackendTable::compiled_default(&registry);
    assert!(
        routes
            .entries()
            .any(|(key, _)| key.server == SERVER && key.tool == TOOL)
    );
    assert_eq!(routes.backend(SERVER, TOOL), Backend::Proxy);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recorded_clone_create_replays_schema_rows_and_git() -> Result<()> {
    let shard: Value = serde_json::from_str(CASES)?;
    let cases = shard["cases"].as_array().context("recorded create cases")?;
    let mut differences = Vec::new();
    assert_eq!(cases.len(), 5);
    for case in cases {
        let fixture = Fixture::open(Setup {
            native: true,
            ..Setup::default()
        })
        .await?;
        fixture
            .pool
            .get()
            .await?
            .execute(
                "INSERT INTO config_store(key, value) VALUES ('code_index.enabled', 'false')",
                &[],
            )
            .await?;
        let variant = case["variant"].as_str().context("recorded variant")?;
        let rows_before = fixture.rows().await?;
        assert_eq!(
            crate::ag4_checkouts_sync::python_recorded_checkout_rows(rows_before),
            fixture.materialize(&recorded_rows(case, "before"), None)?
        );
        assert_eq!(
            fixture.git_state()?,
            fixture.materialize(&recorded_git(&case["git"]["before"]), None)?
        );

        let mut arguments = fixture.materialize(&case["arguments"], None)?;
        if arguments["remote_url"] == "@remote@" {
            arguments["remote_url"] = json!(format!(
                "file://{}",
                fixture.root.join("remote.git").display()
            ));
        }
        let mut reply = create(&fixture, &arguments).await;
        let id = reply["result"]["clone"]["id"]
            .as_str()
            .map(Uuid::parse_str)
            .transpose()?;
        if id.is_some() {
            for field in ["created_at", "updated_at"] {
                let timestamp = reply["result"]["clone"][field]
                    .as_str()
                    .with_context(|| format!("{variant}: clone {field}"))?;
                chrono::DateTime::parse_from_rfc3339(timestamp)?;
                reply["result"]["clone"][field] = json!("<datetime>");
            }
        }
        let expected = fixture.materialize(&case["envelope"], id)?;
        let rows = crate::ag4_checkouts_sync::python_recorded_checkout_rows(fixture.rows().await?);
        let expected_rows = fixture.materialize(&recorded_rows(case, "after"), id)?;
        let expected_git = fixture.materialize(&recorded_git(&case["git"]["after"]), None)?;
        if id.is_some() && matches!(variant, "default" | "explicit") {
            let checkout = clone_path(&fixture, "created");
            let bytes = std::fs::read(checkout.join(".gobby/project.json"))?;
            assert_eq!(
                bytes,
                std::fs::read(fixture.repo.join(".gobby/project.json"))?,
                "{variant}: exact source metadata bytes"
            );
            let metadata: Value = serde_json::from_slice(&bytes)?;
            let key = format!("gobby/clones/{PROJECT_HOME}/created");
            let recorded = &case["git"]["after"][key.as_str()]["project_metadata"];
            assert_eq!(metadata, fixture.materialize(recorded, None)?, "{variant}");
        }
        let git = fixture.git_state()?;
        for (surface, actual, expected) in [
            ("reply", reply, expected),
            ("rows", rows, expected_rows),
            ("git", git, expected_git),
        ] {
            if actual != expected {
                differences.push(format!(
                    "{variant} {surface}: expected {expected}, got {actual}"
                ));
            }
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_create_refuses_path_conflicts_without_touching_the_prior_owner() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    let rows = fixture.rows().await?;
    let existing = clone_path(&fixture, "existing-clone");
    let outside = fixture.root.join("outside");
    std::fs::create_dir(&outside)?;
    std::fs::write(outside.join("owned"), b"original")?;
    let link = clone_path(&fixture, "symlink");
    std::os::unix::fs::symlink(&outside, &link)?;
    for (path, error) in [
        (&existing, "Path already exists"),
        (&link, "Clone path must be directly under"),
        (&outside, "Clone path must be directly under"),
    ] {
        let reply = create(
            &fixture,
            &json!({"branch_name": "safe", "clone_path": path}),
        )
        .await;
        assert!(
            reply["result"]["error"]
                .as_str()
                .is_some_and(|actual| actual.contains(error)),
            "{reply}"
        );
    }
    assert_eq!(fixture.rows().await?, rows);
    assert_eq!(std::fs::read(outside.join("owned"))?, b"original");
    assert_eq!(std::fs::read_link(link)?, outside);
    assert!(fixture.calls().is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_create_refuses_invalid_depth() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    let before = fixture.rows().await?;
    let remote = format!("file://{}", fixture.root.join("remote.git").display());
    let reply = create(
        &fixture,
        &json!({"branch_name": "main", "remote_url": remote, "depth": 0}),
    )
    .await;
    assert!(
        reply["result"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("depth")),
        "{reply}"
    );
    assert!(!clone_path(&fixture, "main").exists());
    assert_eq!(fixture.rows().await?, before);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_create_reuses_a_branch_name_only_inside_the_clone() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::open_default().await?;
    let registry = ToolRegistry::new(families(fixture.context.clone()))?;
    let checkout = clone_path(&fixture, "selected-path");
    std::fs::set_permissions(
        checkout.parent().context("managed project clone root")?,
        std::fs::Permissions::from_mode(0o755),
    )?;
    let reply = registry
        .call(
            SERVER,
            TOOL,
            ToolContext {
                session_id: Some(PARENT.to_string()),
                project_id: Some(PROJECT.to_string()),
                caller: Some(ToolCaller::ApiKey {
                    user_id: OWNER.to_string(),
                }),
                ..ToolContext::default()
            },
            json!({"branch_name": "caller", "base_branch": "main", "clone_path": checkout}),
        )
        .await;
    assert!(reply.is_ok(), "registered clone handler: {reply:?}");
    let reply = reply?;
    assert_eq!(reply["base_commit_sha"], BASE, "{reply}");
    assert_eq!(
        git(&checkout, &["rev-parse", "refs/heads/caller"])?.trim_end(),
        BASE
    );
    assert_eq!(fixture.branch_tip("caller")?.as_deref(), Some(CALLER_TIP));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_create_releases_source_guard_before_destination_effect() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    fixture.change_at_marker(MarkerChange::RequireSourceUnlocked);

    let reply = create(&fixture, &json!({"branch_name": "released"})).await;
    assert!(reply["result"]["clone"]["id"].is_string(), "{reply}");
    let destination = clone_path(&fixture, "released");
    assert!(destination.is_dir());
    assert!(fixture.calls().iter().any(|call| matches!(
        call,
        Call::Marker { checkout, .. } if checkout == &destination
    )));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_create_refuses_pending_project_recovery() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::open(Setup {
        native: true,
        ..Setup::default()
    })
    .await?;
    let journal = fixture.repo.join(".gobby/.project-update-recovery");
    std::fs::create_dir_all(&journal)?;
    std::fs::set_permissions(&journal, std::fs::Permissions::from_mode(0o700))?;
    std::fs::write(journal.join("pending.json"), b"{}")?;
    let before = fixture.rows().await?;
    let reply = create(&fixture, &json!({"branch_name": "pending"})).await;
    assert_eq!(
        reply["result"]["error_code"], "project_metadata_recovery_pending",
        "{reply}"
    );
    assert!(!clone_path(&fixture, "pending").exists());
    assert_eq!(fixture.rows().await?, before);
    assert_eq!(std::fs::read(journal.join("pending.json"))?, b"{}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_create_failed_pin_removes_only_the_new_checkout() -> Result<()> {
    let fixture = Fixture::open(Setup {
        pin: Effect::Fail("pinned fixture refusal"),
        ..Setup::default()
    })
    .await?;
    let sibling = clone_path(&fixture, "unrelated");
    std::fs::create_dir(&sibling)?;
    std::fs::write(sibling.join("owned"), b"untouched sibling")?;
    let before = fixture.snapshot().await?;
    let reply = create(&fixture, &json!({"branch_name": "failed-pin"})).await;
    assert!(
        reply["result"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("pinned fixture refusal")),
        "{reply}"
    );
    assert!(!clone_path(&fixture, "failed-pin").exists());
    assert_eq!(std::fs::read(sibling.join("owned"))?, b"untouched sibling");
    assert_eq!(fixture.snapshot().await?, before);
    assert_eq!(fixture.calls().len(), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_create_refuses_a_managed_ancestor_rebound_through_a_link() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    let before = fixture.rows().await?;
    let pause = fixture.pause_at_pin();
    let clones = fixture.home.join("clones");
    let moved = fixture.root.join("relocated-clones");
    let arguments = json!({"branch_name": "rebound"});
    let (reply, changed) = tokio::join!(create(&fixture, &arguments), async {
        let result = async {
            tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()).await?;
            std::fs::rename(&clones, &moved)?;
            std::os::unix::fs::symlink(&moved, &clones)?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        pause.resume.notify_one();
        result
    });
    changed?;
    assert_eq!(reply["result"]["success"], false, "{reply}");
    assert_eq!(fixture.rows().await?, before);
    assert_eq!(std::fs::read_link(clones)?, moved);
    assert!(
        moved
            .join(PROJECT_HOME)
            .join("existing-clone/.git")
            .is_dir()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_create_can_retry_if_publication_fails_after_the_pin() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    let before = fixture.snapshot().await?;
    tokio::task::block_in_place(|| -> Result<()> {
        connect_readwrite_without_grant(fixture._database.url())?.batch_execute(
            "CREATE FUNCTION fixture_refuse_clone() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN RAISE EXCEPTION 'fixture publication refusal'; END $$;
         CREATE TRIGGER fixture_refuse_clone BEFORE INSERT ON clones
           FOR EACH ROW EXECUTE FUNCTION fixture_refuse_clone();",
        )?;
        Ok(())
    })?;
    let arguments = json!({"branch_name": "publish"});
    let reply = create(&fixture, &arguments).await;
    assert_eq!(reply["result"]["success"], false, "{reply}");
    assert_eq!(
        fixture.calls().len(),
        2,
        "publication follows marker and pin"
    );
    assert_eq!(fixture.snapshot().await?, before);
    assert!(!clone_path(&fixture, "publish").exists());

    tokio::task::block_in_place(|| -> Result<()> {
        connect_readwrite_without_grant(fixture._database.url())?
            .batch_execute("DROP TRIGGER fixture_refuse_clone ON clones")?;
        Ok(())
    })?;
    let reply = create(&fixture, &arguments).await;
    assert_eq!(
        reply["result"]["clone"]["branch_name"], "publish",
        "{reply}"
    );
    assert_eq!(fixture.rows().await?["clones"].as_array().unwrap().len(), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_create_lost_lease_cannot_publish_or_remove_a_replacement_path() -> Result<()> {
    use crate::ag4_checkouts_fence::{arm, rotate};

    let fixture = Arc::new(Fixture::open_default().await?);
    let owner = arm(&fixture._database, &fixture.pool).await?;
    let before = fixture.rows().await?;
    let pause = fixture.pause_at_pin();
    let source_tip = fixture.branch_tip("caller")?;
    let path = clone_path(&fixture, "caller");
    let parked = fixture.root.join("parked-original");
    let worker = Arc::clone(&fixture);
    let mut task = tokio::spawn(async move {
        create(
            &worker,
            &json!({"branch_name": "caller", "base_branch": "main"}),
        )
        .await
    });
    let changed = async {
        tokio::select! {
            entered = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => entered?,
            reply = &mut task => panic!("clone must reach the pin before replying: {}", reply?),
        }
        assert_eq!(
            fixture.rows().await?,
            before,
            "the clone row must wait for the pin"
        );
        rotate(&owner).await?;
        std::fs::rename(&path, &parked)?;
        std::fs::create_dir(&path)?;
        std::fs::write(path.join("successor"), b"preserve this")?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    pause.resume.notify_one();
    let completed = tokio::time::timeout(Duration::from_secs(5), &mut task).await;
    if completed.is_err() {
        task.abort();
        let _ = task.await;
    }
    changed?;
    let reply = completed??;
    assert_eq!(reply["result"]["success"], false, "{reply}");
    assert_eq!(fixture.rows().await?, before);
    assert_eq!(std::fs::read(path.join("successor"))?, b"preserve this");
    assert_eq!(fixture.branch_tip("caller")?, source_tip);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clone_create_cancelled_before_publication_removes_its_checkout() -> Result<()> {
    let fixture = Arc::new(Fixture::open_default().await?);
    let before = fixture.snapshot().await?;
    let pause = fixture.pause_at_pin();
    let path = clone_path(&fixture, "cancelled");
    let worker = Arc::clone(&fixture);
    let mut task =
        tokio::spawn(async move { create(&worker, &json!({"branch_name": "cancelled"})).await });
    let entered = tokio::select! {
        entered = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => entered,
        reply = &mut task => panic!("clone must reach the pin before replying: {}", reply?),
    };
    task.abort();
    let cancelled = task.await;
    pause.resume.notify_one();
    entered?;
    assert!(cancelled.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut checks = tokio::time::interval(Duration::from_millis(20));
        while path.exists() {
            checks.tick().await;
        }
    })
    .await?;
    assert_eq!(fixture.snapshot().await?, before);
    Ok(())
}
